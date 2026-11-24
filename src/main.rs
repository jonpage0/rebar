#[tokio::main]
async fn main() {
    if let Err(err) = agy_devkit::cli::run().await {
        eprintln!("agy-devkit: {err}");
        std::process::exit(1);
    }
}
