//! The local address a server says it listens on, from a line of its output,
//! such as Vite's `Local: http://localhost:5173/`.

/// The hosts that mean this machine.
const LOCAL_HOSTS: [&str; 6] = ["localhost", "127.0.0.1", "0.0.0.0", "[::1]", "[::]", "::1"];

/// The first local `http` or `https` address in `line` (plain text), with a
/// wildcard host (`0.0.0.0`, `[::]`) written as `localhost`, which a browser
/// can open.
pub fn local_url(line: &str) -> Option<String> {
    let mut rest = line;
    while let Some(start) = rest.find("http") {
        let candidate = &rest[start..];
        let after = candidate.strip_prefix("https://").or_else(|| candidate.strip_prefix("http://"));
        if let Some(after) = after {
            let scheme = &candidate[..candidate.len() - after.len()];
            let end = after
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`' | ',' | ')'))
                .unwrap_or(after.len());
            let address = after[..end].trim_end_matches(['.', ';', ':']);
            let host_end = address.find('/').unwrap_or(address.len());
            let authority = &address[..host_end];
            let host = host_of(authority);
            if LOCAL_HOSTS.contains(&host) || host.ends_with(".localhost") {
                let shown = match host {
                    "0.0.0.0" | "[::]" | "::1" => authority.replacen(host, "localhost", 1),
                    _ => authority.to_owned(),
                };
                return Some(format!("{scheme}{shown}{}", &address[host_end..]));
            }
        }
        rest = &rest[start + 4..];
    }
    None
}

/// The host of `authority` (`host:port`), with an IPv6 one in its brackets.
fn host_of(authority: &str) -> &str {
    if authority.starts_with('[') {
        return authority.find(']').map_or(authority, |end| &authority[..=end]);
    }
    authority.split(':').next().unwrap_or(authority)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_what_servers_say() {
        let cases = [
            ("  ➜  Local:   http://localhost:5173/", Some("http://localhost:5173/")),
            ("Serving HTTP on 0.0.0.0 port 8000 (http://0.0.0.0:8000/) ...", Some("http://localhost:8000/")),
            ("ready - started server on http://127.0.0.1:3000.", Some("http://127.0.0.1:3000")),
            ("Listening on https://[::]:8443/app", Some("https://localhost:8443/app")),
            ("see https://example.com/docs, then http://localhost:4000", Some("http://localhost:4000")),
            ("api at http://app.localhost:8080/v1", Some("http://app.localhost:8080/v1")),
            ("  ➜  Network: http://192.168.1.4:5173/", None),
            ("no address here", None),
        ];
        for (line, expected) in cases {
            assert_eq!(local_url(line).as_deref(), expected, "{line}");
        }
    }
}
