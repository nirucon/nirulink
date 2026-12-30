const USAGE: &str = "usage: nirulink serve | trust HOST|--list|--remove HOST|--fleet [--list] [--yes] | handoff [HOST [--dry-run] [--json] [--workspace N] [--keep] [--timeout S]] | pins [status|list|sync|on|off] | --version";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = args.get(1..).unwrap_or(&[]);
    let result = match args.first().map(String::as_str) {
        Some("--version") | Some("-V") => {
            println!("nirulink {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Some("serve") => nirulink::serve::run(rest),
        Some("trust") => nirulink::trust::command(rest),
        Some("handoff") => nirulink::handoff::run(rest),
        Some("pins") => nirulink::pinsync::command(rest),
        Some("-h") | Some("--help") | Some("help") => {
            println!("{USAGE}");
            Ok(0)
        }
        _ => {
            eprintln!("{USAGE}");
            Ok(1)
        }
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("nirulink: {e}");
            std::process::exit(1);
        }
    }
}
