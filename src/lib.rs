#![deny(unsafe_code)]

pub mod platform;
pub mod ui;
pub mod usage;

pub const APP_ICON_PNG: &[u8] = include_bytes!("../assets/app-icon.png");
