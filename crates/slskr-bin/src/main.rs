include!(concat!(env!("OUT_DIR"), "/web_ui.rs"));

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    slskr::run(slskr::Cli::parse(), WEB_UI).await
}
