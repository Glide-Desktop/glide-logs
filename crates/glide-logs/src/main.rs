mod app;
mod export;
mod ipc;

use glide_sdk::{Chrome, Settings};

pub const APP_ID: &str = "glide-logs";
pub const BUS_NAME: &str = "org.glide.Logs";

fn main() -> iced::Result {
    let settings = Settings::new(APP_ID)
        .size(1080.0, 700.0)
        .min_size(680.0, 460.0)
        .fonts(glide_sdk::theme::MONO_FONTS)
        .single_instance(BUS_NAME)
        .chrome(Chrome::Standard);
    glide_sdk::run::<app::LogsApp>(settings)
}
