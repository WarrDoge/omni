use std::process::ExitCode;

fn main() -> ExitCode {
    prek::main_from(std::env::args_os())
}
