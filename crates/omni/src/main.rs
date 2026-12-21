// Ensure the performance allocator crate is linked into the single unified binary.
extern crate uv_performance_memory_allocator;

mod dispatch;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = wild::args_os().collect();
    dispatch::run(args)
}
