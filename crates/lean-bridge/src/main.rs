fn main() {
    match lean_bridge::run_cli(std::env::args_os()) {
        Ok(msg) => {
            if msg.ends_with('\n') {
                print!("{msg}");
            } else {
                println!("{msg}");
            }
        }
        Err(err) => {
            let code = err.exit_code().as_i32();
            let text = err.to_string();
            if text.ends_with('\n') {
                eprint!("{text}");
            } else {
                eprintln!("{text}");
            }
            std::process::exit(code);
        }
    }
}
