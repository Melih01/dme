//! `dme-api` binary; see [`sim_backend::cli`].
fn main() -> Result<(), Box<dyn std::error::Error>> {
    sim_backend::cli::main()
}
