//! Commands that finish quickly and need no terminal. They can run in the
//! worker of the Windows service instead of starting a new WSL process.

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// Safe to repeat through another path.
    Read,
    Change,
}
/// Both sides check this list. Everything else keeps its own process, because
/// it streams, waits, downloads or reads input.
pub fn kind(args: &[String]) -> Option<Kind> {
    let mut words = args.iter().map(String::as_str).collect::<Vec<_>>();
    for prefix in ["core", "container"] {
        if words.first() == Some(&prefix) {
            words.remove(0);
        }
    }
    let (op, rest) = words.split_first()?;
    let next = rest.first().copied().unwrap_or_default();
    match *op {
        "ps" | "list" | "ls" | "images" | "inspect" | "port" => Some(Kind::Read),
        "logs" if !rest.iter().any(|a| matches!(*a, "-f" | "--follow")) => Some(Kind::Read),
        "network" | "volume" | "image" => match next {
            "ls" | "inspect" | "endpoints" => Some(Kind::Read),
            "create" | "rm" => Some(Kind::Change),
            _ => None,
        },
        "compose" => {
            let mut at = 0;
            while rest.get(at).is_some_and(|a| a.starts_with('-')) {
                at += 2;
            }
            (rest.get(at..) == Some(&["ps"])).then_some(Kind::Read)
        }
        "run" if matches!(next, "-d" | "--detach") => Some(Kind::Change),
        "create" | "rm" | "rmi" | "pause" | "unpause" => Some(Kind::Change),
        _ => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_short_commands() {
        let check = |raw: &str| kind(&raw.split(' ').map(String::from).collect::<Vec<_>>());
        for raw in [
            "core ps -a",
            "ps",
            "container ls",
            "core logs --tail 5 web",
            "core compose -f a.yaml -p demo ps",
            "volume inspect data",
        ] {
            assert_eq!(check(raw), Some(Kind::Read), "{raw}");
        }
        for raw in [
            "core create busybox",
            "core run -d busybox",
            "core rm -f web",
        ] {
            assert_eq!(check(raw), Some(Kind::Change), "{raw}");
        }
        for raw in [
            "core logs -f web",
            "core exec web sh",
            "core run --rm busybox",
            "core compose up -d",
            "core compose ps web",
            "core pull busybox",
            "core login",
            "core stop web",
            "daemon",
        ] {
            assert_eq!(check(raw), None, "{raw}");
        }
        assert_eq!(kind(&[]), None);
    }
}
