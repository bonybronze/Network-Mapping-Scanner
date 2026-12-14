#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> std::process::ExitCode {
    cyberspace_mapping_scanner::worker_main().await
}
