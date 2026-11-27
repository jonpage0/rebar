#[tokio::main]
async fn main() {
    if let Err(err) = rebar_mcp::cli::run().await {
        eprintln!("rebar: {err}");
        std::process::exit(1);
    }
}
