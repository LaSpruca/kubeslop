//! Extensions compiled to WebAssembly components, loaded while running.
//!
//! Each call gets an instance of its own, made from one compiled ahead of time, and thrown away
//! after: nothing an extension keeps in memory outlives a call, so nothing one person's call
//! left behind can reach another's. An instance reaches nothing but the host's functions: no
//! files, no network, no clock beyond what WASI's basics need.

use std::{
    sync::{Arc, LazyLock},
    thread,
    time::Duration,
};

use kubeslop_extension::{Host, MetricsAnswer, MetricsRequest, Target};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use services_api::{ActionResult, ErrorKind, ExtensionInfo, Manifest, ServiceError, UiNode};
use wasmtime::{
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder,
    component::{Component, HasSelf, Linker, ResourceTable},
};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

use crate::extensions::{Refusing, Runnable};

mod bindings {
    wasmtime::component::bindgen!({
        path: "../extension-sdk/wit",
        world: "extension",
    });
}

use bindings::{Extension, ExtensionPre, kubeslop::extension::host};

/// How often the clock that ends long calls ticks.
const TICK: Duration = Duration::from_millis(100);

/// What one instance may use. Limits can be tightened by whoever loads the extension.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Memory, in bytes.
    pub memory: usize,
    /// How long a call may run, waiting on the cluster included.
    pub time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory: 64 << 20,
            time: Duration::from_secs(30),
        }
    }
}

static ENGINE: LazyLock<Engine> = LazyLock::new(|| {
    let mut config = Config::new();
    config.wasm_component_model(true).epoch_interruption(true);
    let engine = Engine::new(&config).expect("the WebAssembly engine starts");
    // Calls past their time are stopped the next time the extension runs its own code.
    let ticking = engine.weak();
    thread::Builder::new()
        .name("extension clock".into())
        .spawn(move || {
            while let Some(engine) = ticking.upgrade() {
                engine.increment_epoch();
                drop(engine);
                thread::sleep(TICK);
            }
        })
        .expect("the extension clock starts");
    engine
});

struct State {
    host: Arc<dyn Host + Send + Sync>,
    wasi: WasiCtx,
    table: ResourceTable,
    limits: StoreLimits,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl host::Host for State {
    fn kubernetes(&mut self, request: String) -> Result<String, String> {
        let request = parse(&request).map_err(|error| json(&error))?;
        self.host
            .kubernetes(request)
            .map(|body| json(&body))
            .map_err(|error| json(&error))
    }

    fn config(&mut self) -> String {
        json(&self.host.config())
    }

    fn log(&mut self, level: host::Level, message: String) {
        let level = match level {
            host::Level::Error => kubeslop_extension::Level::Error,
            host::Level::Warn => kubeslop_extension::Level::Warn,
            host::Level::Info => kubeslop_extension::Level::Info,
            host::Level::Debug => kubeslop_extension::Level::Debug,
        };
        self.host.log(level, &message);
    }

    fn cluster(&mut self) -> String {
        json(&self.host.cluster())
    }

    fn fetch(&mut self, request: String) -> Result<String, String> {
        let request = parse(&request).map_err(|error| json(&error))?;
        self.host
            .fetch(request)
            .map(|response| json(&response))
            .map_err(|error| json(&error))
    }
}

/// A WebAssembly extension, compiled and ready to make instances of.
pub struct WasmExtension {
    pre: ExtensionPre<State>,
    info: ExtensionInfo,
    limits: Limits,
}

impl WasmExtension {
    /// Compiles a component. Slow for large ones: call it off the async threads.
    pub fn load(bytes: &[u8], limits: Limits) -> Result<Self, ServiceError> {
        let component = Component::new(&ENGINE, bytes).map_err(|error| {
            ServiceError::new(
                ErrorKind::Invalid,
                format!("This isn't an extension kubeslop can run: {error:#}"),
            )
        })?;
        let mut linker = Linker::new(&ENGINE);
        wasmtime_wasi::p2::add_to_linker_sync(&mut linker).map_err(trapped)?;
        Extension::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state).map_err(trapped)?;
        let pre = linker.instantiate_pre(&component).map_err(|error| {
            ServiceError::new(
                ErrorKind::Unsupported,
                format!("The extension asks for what kubeslop doesn't offer: {error:#}"),
            )
        })?;
        let pre = ExtensionPre::new(pre).map_err(trapped)?;
        let mut extension = Self {
            pre,
            info: ExtensionInfo {
                id: String::new(),
                name: String::new(),
                version: String::new(),
                contributions: Vec::new(),
            },
            limits,
        };
        extension.info = extension.call(Arc::new(Refusing), |guest, store| {
            let info = guest.call_info(store).map_err(trapped)?;
            parse(&info)
        })?;
        Ok(extension)
    }

    /// Runs `call` on a new instance whose host is `host`.
    fn call<T>(
        &self,
        host: Arc<dyn Host + Send + Sync>,
        call: impl FnOnce(
            &bindings::exports::kubeslop::extension::guest::Guest,
            &mut Store<State>,
        ) -> Result<T, ServiceError>,
    ) -> Result<T, ServiceError> {
        let state = State {
            host,
            wasi: WasiCtx::builder().build(),
            table: ResourceTable::new(),
            limits: StoreLimitsBuilder::new()
                .memory_size(self.limits.memory)
                .instances(16)
                .build(),
        };
        let mut store = Store::new(&ENGINE, state);
        store.limiter(|state| &mut state.limits);
        let ticks = (self.limits.time.as_millis() / TICK.as_millis()).max(1) as u64;
        store.set_epoch_deadline(ticks);
        store.epoch_deadline_trap();
        let instance = self.pre.instantiate(&mut store).map_err(trapped)?;
        call(instance.kubeslop_extension_guest(), &mut store)
    }

    fn answer<T: DeserializeOwned>(answer: Result<String, String>) -> Result<T, ServiceError> {
        match answer {
            Ok(value) => parse(&value),
            Err(error) => Err(parse(&error).unwrap_or_else(|_| {
                ServiceError::new(ErrorKind::Other, format!("The extension failed: {error}"))
            })),
        }
    }
}

impl Runnable for WasmExtension {
    fn info(&self) -> ExtensionInfo {
        self.info.clone()
    }

    fn render(
        &self,
        host: Arc<dyn Host + Send + Sync>,
        target: &Target,
        view: &str,
        input: &Value,
    ) -> Result<UiNode, ServiceError> {
        self.call(host, |guest, store| {
            let answer = guest
                .call_render(store, &json(target), view, &json(input))
                .map_err(trapped)?;
            Self::answer(answer)
        })
    }

    fn invoke(
        &self,
        host: Arc<dyn Host + Send + Sync>,
        target: &Target,
        action: &str,
        input: &Value,
    ) -> Result<ActionResult, ServiceError> {
        self.call(host, |guest, store| {
            let answer = guest
                .call_invoke(store, &json(target), action, &json(input))
                .map_err(trapped)?;
            Self::answer(answer)
        })
    }

    fn metrics(
        &self,
        host: Arc<dyn Host + Send + Sync>,
        target: &Target,
        request: &MetricsRequest,
    ) -> Result<MetricsAnswer, ServiceError> {
        self.call(host, |guest, store| {
            let answer = guest
                .call_metrics(store, &json(target), &json(request))
                .map_err(trapped)?;
            Self::answer(answer)
        })
    }
}

/// The file in a package that holds the component.
pub const COMPONENT: &str = "extension.wasm";
/// The file in a package that holds the manifest.
pub const MANIFEST: &str = "kubeslop-extension.yaml";

impl Limits {
    /// What `manifest` asks for, but no more than these.
    pub fn within(self, manifest: &Manifest) -> Self {
        Self {
            memory: manifest
                .memory()
                .map_or(self.memory, |memory| memory.min(self.memory)),
            time: manifest.timeout_seconds().map_or(self.time, |seconds| {
                Duration::from_secs(seconds).min(self.time)
            }),
        }
    }
}

/// Reads a manifest, checking what can be checked without running anything.
pub fn read_manifest(text: &str) -> Result<Manifest, ServiceError> {
    let manifest: Manifest = serde_yaml::from_str(text).map_err(|error| {
        ServiceError::new(
            ErrorKind::Invalid,
            format!("The manifest can't be read: {error}"),
        )
    })?;
    if !Manifest::id_is_valid(&manifest.id) {
        return Err(ServiceError::new(
            ErrorKind::Invalid,
            format!(
                "{:?} isn't an extension id: write it as reverse DNS, such as nz.example.hello",
                manifest.id
            ),
        ));
    }
    Ok(manifest)
}

/// Loads a component with its manifest, holding it to the manifest. The component has to say
/// it is what the manifest says.
pub fn load_package(
    component: &[u8],
    manifest: Manifest,
    config: Value,
    most: Limits,
) -> Result<crate::Loaded, ServiceError> {
    let extension = WasmExtension::load(component, most.within(&manifest))?;
    let info = &extension.info;
    if info.id != manifest.id || info.version != manifest.version {
        return Err(ServiceError::new(
            ErrorKind::Invalid,
            format!(
                "The manifest is for {} {}, but the component is {} {}",
                manifest.id, manifest.version, info.id, info.version
            ),
        ));
    }
    Ok(crate::Loaded::shared(Arc::new(extension), config).with_manifest(manifest))
}

/// Loads the package in `directory`: its component, its manifest, and the settings in
/// `config.json` beside them if there are any.
pub fn load_package_directory(
    directory: &std::path::Path,
    most: Limits,
) -> Result<crate::Loaded, ServiceError> {
    let read = |name: &str| {
        std::fs::read(directory.join(name))
            .map_err(|error| ServiceError::new(ErrorKind::NotFound, format!("{name}: {error}")))
    };
    let manifest = read_manifest(&String::from_utf8_lossy(&read(MANIFEST)?))?;
    let config = read("config.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    load_package(&read(COMPONENT)?, manifest, config, most)
}

/// Every package in `directory`, one to a folder. Those that can't be loaded are left out, and
/// said why.
pub fn load_directory(directory: &std::path::Path, most: Limits) -> Vec<crate::Loaded> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            log::warn!(
                "can't read extensions from {}: {error}",
                directory.display()
            );
            return Vec::new();
        }
    };
    let mut paths: Vec<_> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| match load_package_directory(&path, most) {
            Ok(loaded) => {
                log::info!(
                    "loaded the extension {} {} from {}",
                    loaded.info.id,
                    loaded.info.version,
                    path.display()
                );
                Some(loaded)
            }
            Err(error) => {
                log::warn!(
                    "can't load the extension in {}: {}",
                    path.display(),
                    error.message
                );
                None
            }
        })
        .collect()
}

/// A trap, or a failure to start: the extension stopped, rather than answering with an error.
fn trapped(error: wasmtime::Error) -> ServiceError {
    let message = match error.downcast_ref::<wasmtime::Trap>() {
        Some(wasmtime::Trap::Interrupt) => "The extension took too long and was stopped".into(),
        Some(trap) => format!("The extension stopped: {trap}"),
        None => format!("The extension stopped: {error:#}"),
    };
    ServiceError::new(ErrorKind::Other, message)
}

fn json(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".into())
}

fn parse<T: DeserializeOwned>(text: &str) -> Result<T, ServiceError> {
    serde_json::from_str(text).map_err(|error| {
        ServiceError::new(
            ErrorKind::Invalid,
            format!("The extension answered with something kubeslop can't read: {error}"),
        )
    })
}
