use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    ran_dev::App::new().run_cli().await
}
