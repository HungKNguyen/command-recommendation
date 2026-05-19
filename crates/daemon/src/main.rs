use command_rec_shared::Config;
use tracing_subscriber::EnvFilter;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    match Config::load() {
        Ok(config) => {
            tracing::info!(?config, "Loaded configuration");
        }
        Err(e) => {
            tracing::error!("Configuration error: {e}");
            std::process::exit(1);
        }
    }
}
