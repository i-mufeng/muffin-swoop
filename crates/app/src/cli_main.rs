// Console-subsystem binary on Windows: stdout, redirection and process waiting
// work without attaching a console to the graphical executable.
#[allow(dead_code)] // The CLI drives browser actions but not the GUI-only integration helpers.
mod browsers;
mod checksum;
mod cli;
#[allow(dead_code)] // The GUI owns the server half; this binary only uses its client.
mod instance;
#[allow(dead_code)] // The command line never opens the database, so it has no saved language to read.
mod locale;

fn main() -> std::process::ExitCode {
    cli::attach_parent_console();
    std::process::ExitCode::from(cli::run(std::env::args_os().skip(1)))
}
