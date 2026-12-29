//! The WebAssembly side of an extension: turns the calls kubeslop makes through the component
//! interface into calls on an [`Extension`](crate::Extension), and its calls on the
//! [`Host`](crate::Host) into imports. Extensions don't use this directly; they call
//! [`export_extension!`](crate::export_extension).

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
    AuthenticateRequest, ClusterInfo, Error, ErrorKind, Extension, HttpRequest, HttpResponse,
    KubeRequest, Level, MetricsRequest, Target,
};

wit_bindgen::generate!({
    path: "wit",
    world: "extension",
    pub_export_macro: true,
    export_macro_name: "__export_extension_component",
    default_bindings_module: "kubeslop_extension::guest",
});

use exports::kubeslop::extension::guest::Guest;
use kubeslop::extension::host as imports;

unsafe extern "Rust" {
    /// Defined by `export_extension!` in the extension's own crate.
    safe fn __kubeslop_extension() -> &'static dyn Extension;
}

/// What kubeslop calls. Public only for `export_extension!`.
#[doc(hidden)]
pub struct Component;

impl Guest for Component {
    fn info() -> String {
        json(&__kubeslop_extension().info())
    }

    fn render(target: String, view: String, input: String) -> Result<String, String> {
        let (target, input) = arguments(&target, &input)?;
        __kubeslop_extension()
            .render(&ImportedHost, &target, &view, &input)
            .map(|node| json(&node))
            .map_err(|error| json(&error))
    }

    fn invoke(target: String, action: String, input: String) -> Result<String, String> {
        let (target, input) = arguments(&target, &input)?;
        __kubeslop_extension()
            .invoke(&ImportedHost, &target, &action, &input)
            .map(|done| json(&done))
            .map_err(|error| json(&error))
    }

    fn metrics(target: String, request: String) -> Result<String, String> {
        let target: Target = parse(&target).map_err(|error| json(&error))?;
        let request: MetricsRequest = parse(&request).map_err(|error| json(&error))?;
        __kubeslop_extension()
            .metrics(&ImportedHost, &target, &request)
            .map(|answer| json(&answer))
            .map_err(|error| json(&error))
    }

    fn authenticate(request: String) -> Result<String, String> {
        let request: AuthenticateRequest = parse(&request).map_err(|error| json(&error))?;
        __kubeslop_extension()
            .authenticate(&ImportedHost, &request)
            .map(|answer| json(&answer))
            .map_err(|error| json(&error))
    }
}

fn arguments(target: &str, input: &str) -> Result<(Target, Value), String> {
    let target = parse(target).map_err(|error| json(&error))?;
    let input = match input {
        "" => Value::Null,
        input => parse(input).map_err(|error| json(&error))?,
    };
    Ok((target, input))
}

fn json(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".into())
}

fn parse<T: DeserializeOwned>(text: &str) -> Result<T, Error> {
    serde_json::from_str(text).map_err(|error| Error::new(ErrorKind::Invalid, error.to_string()))
}

/// The host, reached through the component's imports.
struct ImportedHost;

impl crate::Host for ImportedHost {
    fn kubernetes(&self, request: KubeRequest) -> Result<Value, Error> {
        match imports::kubernetes(&json(&request)) {
            Ok(body) => parse(&body),
            Err(error) => {
                Err(parse(&error).unwrap_or_else(|_| Error::new(ErrorKind::Other, error)))
            }
        }
    }

    fn config(&self) -> Value {
        parse(&imports::config()).unwrap_or(Value::Null)
    }

    fn log(&self, level: Level, message: &str) {
        let level = match level {
            Level::Error => imports::Level::Error,
            Level::Warn => imports::Level::Warn,
            Level::Info => imports::Level::Info,
            Level::Debug => imports::Level::Debug,
        };
        imports::log(level, message);
    }

    fn cluster(&self) -> ClusterInfo {
        parse(&imports::cluster()).unwrap_or_else(|_| ClusterInfo {
            context: "".into(),
            kubeconfig_names: Vec::new(),
            in_cluster: false,
        })
    }

    fn fetch(&self, request: HttpRequest) -> Result<HttpResponse, Error> {
        match imports::fetch(&json(&request)) {
            Ok(response) => parse(&response),
            Err(error) => {
                Err(parse(&error).unwrap_or_else(|_| Error::new(ErrorKind::Other, error)))
            }
        }
    }
}

/// Makes `$extension`, which implements [`Extension`] and [`Default`], what this crate's
/// WebAssembly component runs. Build the crate as a `cdylib` for `wasm32-wasip2` with this
/// crate's `guest` feature.
///
/// ```ignore
/// #[derive(Default)]
/// struct Hello;
/// impl kubeslop_extension::Extension for Hello { /* … */ }
/// kubeslop_extension::export_extension!(Hello);
/// ```
#[macro_export]
macro_rules! export_extension {
    ($extension:ty) => {
        #[unsafe(no_mangle)]
        fn __kubeslop_extension() -> &'static dyn $crate::Extension {
            static EXTENSION: ::std::sync::OnceLock<$extension> = ::std::sync::OnceLock::new();
            EXTENSION.get_or_init(<$extension as ::core::default::Default>::default)
        }
        use $crate::guest::Component as __KubeslopExtensionComponent;
        $crate::guest::__export_extension_component!(
            __KubeslopExtensionComponent with_types_in $crate::guest
        );
    };
}
