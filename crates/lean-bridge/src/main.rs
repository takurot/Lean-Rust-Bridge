use lean_bridge_runtime::oracle::ExitCode;

fn main() {
    let resp = lean_bridge::run_cli_with_exit(std::env::args_os());
    if !resp.stdout.is_empty() {
        if resp.stdout.ends_with('\n') {
            print!("{}", resp.stdout);
        } else {
            println!("{}", resp.stdout);
        }
    }
    if !resp.stderr.is_empty() {
        if resp.stderr.ends_with('\n') {
            eprint!("{}", resp.stderr);
        } else {
            eprintln!("{}", resp.stderr);
        }
    }
    if resp.exit_code != ExitCode::Success {
        std::process::exit(resp.exit_code.as_i32());
    }
}
