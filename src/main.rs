mod cli;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    pico_connect_linux::desktop::gst_pipeline::run_if_requested();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "pico_connect_linux=info".into()),
        )
        .init();

    cli::run().await
}
