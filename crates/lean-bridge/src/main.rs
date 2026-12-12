fn main() {
    match lean_bridge::run_cli(std::env::args()) {
        Ok(msg) => println!("{msg}"),
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    }
}
