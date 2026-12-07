#[tokio::main]
async fn main() -> anyhow::Result<()> {
    katana_dashboard::run_dashboard_standalone().await
}
