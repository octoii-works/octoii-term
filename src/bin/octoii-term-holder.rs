use octoii_term::{HolderLaunchConfig, TermError, run_holder_main};

fn main() -> Result<(), TermError> {
    run_holder_main(HolderLaunchConfig::from_args(std::env::args_os().skip(1))?)
}
