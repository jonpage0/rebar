#[tokio::main]
async fn main() {
    if let Err(err) = agy_rebar::cli::run().await {
        eprintln!("agy-rebar: {err}");
        std::process::exit(1);
    }
}
