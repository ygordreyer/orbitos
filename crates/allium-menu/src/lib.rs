#![deny(clippy::all)]
#![warn(rust_2018_idioms)]

mod allium_menu;
pub mod open_trace;
mod retroarch_info;
pub mod view;

pub use allium_menu::{AlliumMenu, save_state_screenshot};
pub use retroarch_info::RetroArchInfo;
