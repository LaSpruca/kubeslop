#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! The whole application in one process: the interface calls the backend directly, so nothing
//! listens on a port.

use std::{fs, path::PathBuf, rc::Rc, sync::Arc};

use anyhow::Context as _;
use gpui::App;
use ui::{demo::DemoServices, shell, stores::settings::Host};

struct Desktop {
    settings: Option<PathBuf>,
}

impl Host for Desktop {
    fn load_settings(&self) -> Option<String> {
        fs::read_to_string(self.settings.as_ref()?).ok()
    }

    fn save_settings(&self, settings: &str) -> anyhow::Result<()> {
        let Some(path) = &self.settings else {
            return Ok(());
        };
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory)?;
        }
        // Write beside it and swap, so a crash can't leave half a file.
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, settings).context("writing settings")?;
        fs::rename(&temporary, path).context("replacing settings")
    }

    fn draws_title_bar(&self) -> bool {
        true
    }

    fn has_files(&self) -> bool {
        true
    }
}

fn main() {
    env_logger::init();
    gpui_platform::application().with_assets(ui::assets::Assets).run(|cx: &mut App| {
        let services = Arc::new(DemoServices::new(cx.background_executor().clone(), true));
        shell::init(services, Rc::new(Desktop { settings: None }), cx);
        shell::run(cx);
    });
}
