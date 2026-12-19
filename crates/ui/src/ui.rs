//! The interface, written against [`services_api::Services`] and nothing else, so that it runs
//! the same on the desktop and in the browser.

mod ansi;
pub mod assets;
pub mod components;
mod config_data;
mod copy_menu;
pub mod demo;
pub mod nav;
pub mod overlays;
pub mod picker;
mod schema;
pub mod shell;
pub mod stores;
pub mod theme;
pub mod time;
pub mod views;
pub mod workspace;

#[cfg(test)]
mod tests;
