use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    match tachirust_server::run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("tachirust fatal error: {err}");
            ExitCode::FAILURE
        }
    }
}
