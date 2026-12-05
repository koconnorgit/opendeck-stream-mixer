use openaction::OpenActionResult;

mod art_resolve;
mod audio;
mod gfx;
mod kick;
mod media_session;
mod memory;
mod reconcile;
mod mixer;
mod mpris;
mod plugin;
mod scroll;
mod session;
mod tab_bridge;
mod utils;
mod window_icons;

#[tokio::main]
async fn main() -> OpenActionResult<()> {
    simplelog::TermLogger::init(
        simplelog::LevelFilter::Debug,
        simplelog::Config::default(),
        simplelog::TerminalMode::Stdout,
        simplelog::ColorChoice::Never,
    )
    .unwrap();

    println!("Starting Stream Mixer plugin...");

    plugin::init().await
}
