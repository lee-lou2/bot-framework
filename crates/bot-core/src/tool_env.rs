//! Names a tool may not use, shared by profile validation and broker execution: reserved environment variables and this machine as an egress host.

use std::net::Ipv4Addr;

/// True for `localhost`, loopback addresses, and number forms that may be one (`127.1`, `0x7f.0.0.1`, `2130706433`).
/// The tool sandbox connects to loopback directly, past the proxy that vets addresses, so no local tool may declare it;
/// host `private_egress` maps a name to a local service instead.
pub fn names_this_machine(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    let last = host.rsplit('.').next().unwrap_or_default();
    let numeric =
        !last.is_empty() && (last.bytes().all(|b| b.is_ascii_digit()) || last.starts_with("0x"));
    numeric
        && host
            .parse::<Ipv4Addr>()
            .map_or(true, |ip| ip.is_loopback() || ip.is_unspecified())
}

pub fn forbidden_env_name(name: &str) -> bool {
    let valid = !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    const EXACT: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "TMPDIR",
        "IFS",
        "ENV",
        "BASH_ENV",
        "SHELLOPTS",
        "BASHOPTS",
        "PS4",
        "PWD",
        "OLDPWD",
        "NODE_OPTIONS",
        "NODE_PATH",
        "NODE_EXTRA_CA_CERTS",
        "SANDBOX_RUNTIME",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "CURL_CA_BUNDLE",
        "NODE_TLS_REJECT_UNAUTHORIZED",
        "NODE_USE_ENV_PROXY",
        "BUN_OPTIONS",
        "ZDOTDIR",
        "_",
    ];
    const PREFIX: &[&str] = &[
        "LD_",
        "DYLD_",
        "BASH_FUNC_",
        "SRT_",
        "CLAUDE_",
        "BOT_",
        "NPM_CONFIG_",
        "PYTHON",
        "RUBY",
        "PERL",
        "GIT_",
        "BUNDLE_",
        "JAVA_",
        "JDK_",
        "_JAVA_",
    ];
    !valid
        || EXACT.contains(&name)
        || PREFIX.iter().any(|p| name.starts_with(p))
        || name.ends_with("_PROXY")
}

#[cfg(test)]
mod tests {
    use super::{forbidden_env_name, names_this_machine};

    #[test]
    fn every_spelling_of_this_machine_is_recognised_and_other_hosts_are_not() {
        for host in [
            "localhost",
            "LOCALHOST.",
            "api.localhost",
            "127.0.0.1",
            "127.9.9.9",
            "0.0.0.0",
            "127.1",
            "2130706433",
            "0x7f.0.0.1",
            "127.0.0.0x1",
        ] {
            assert!(names_this_machine(host), "{host}");
        }
        for host in [
            "api.example",
            "localhost.example",
            "tool.internal",
            "10.0.0.5",
            "93.184.216.34",
            "0xcafe.example",
        ] {
            assert!(!names_this_machine(host), "{host}");
        }
    }

    #[test]
    fn profile_settings_cannot_replace_host_transport_or_interpreter_settings() {
        for name in [
            "PATH",
            "LD_PRELOAD",
            "BOT_STATE_DIR",
            "ALL_PROXY",
            "PYTHONPATH",
            "GIT_CONFIG_GLOBAL",
            "NODE_OPTIONS",
            "SSL_CERT_FILE",
            "lowercase",
        ] {
            assert!(forbidden_env_name(name), "{name}");
        }
        assert!(!forbidden_env_name("CALENDAR_NAME"));
        assert!(!forbidden_env_name("SERVICE_PORT"));
    }
}
