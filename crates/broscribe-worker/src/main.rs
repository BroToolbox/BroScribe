//! `broscribe-worker` executable entry point; implementation and unit tests live in [`broscribe_worker::entry`].

fn main() -> std::process::ExitCode {
    broscribe_worker::entry::main()
}
