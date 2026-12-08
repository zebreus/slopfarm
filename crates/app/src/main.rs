//! slopfarm: an OpenAI-compatible LLM gateway with a read-only dashboard.

mod api;
#[cfg(feature = "server")]
mod server;
#[cfg(feature = "server")]
mod telemetry;
mod ui;

fn main() {
    #[cfg(feature = "server")]
    server::launch();
    #[cfg(not(feature = "server"))]
    dioxus::launch(ui::App);
}
