//! PostgreSQL libpq `DATABASE_URL` parsing and `.pgpass` credential formatting.

use std::collections::BTreeMap;
use std::fmt;

use url::{Host, Url};
use zeroize::Zeroize;

const DEFAULT_PG_PORT: u16 = 5432;

/// Parsed PostgreSQL connection parameters derived strictly from `DATABASE_URL`.
///
/// Supports single-host and multi-host libpq URIs (`host1:5432,host2:5433`), never exposes
/// passwords in [`fmt::Debug`], and zeroizes password bytes on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct PgConnectionConfig {
    pub host: String,
    pub port: u16,
    pub hosts: Vec<(String, u16)>,
    pub database: String,
    pub user: String,
    pub password: Option<String>,
    pub sslmode: Option<String>,
    pub sslrootcert: Option<String>,
    pub sslcert: Option<String>,
    pub sslkey: Option<String>,
    pub channel_binding: Option<String>,
    pub target_session_attrs: Option<String>,
    pub options: Option<String>,
    pub connect_timeout: Option<String>,
    pub application_name: Option<String>,
}

impl Drop for PgConnectionConfig {
    fn drop(&mut self) {
        if let Some(ref mut pw) = self.password {
            pw.zeroize();
        }
    }
}

impl fmt::Debug for PgConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgConnectionConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("hosts", &self.hosts)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("sslmode", &self.sslmode)
            .field("channel_binding", &self.channel_binding)
            .field("target_session_attrs", &self.target_session_attrs)
            .finish()
    }
}

fn reject_control_chars(value: &str, field: &str) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!(
            "DATABASE_URL {field} must not contain control characters"
        ));
    }
    Ok(())
}

fn percent_decode_str(raw: &str, field: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err(format!("DATABASE_URL {field} has truncated percent-escape"));
            }
            let hi = decode_hex_nibble(bytes[idx + 1])
                .ok_or_else(|| format!("DATABASE_URL {field} has invalid percent-escape"))?;
            let lo = decode_hex_nibble(bytes[idx + 2])
                .ok_or_else(|| format!("DATABASE_URL {field} has invalid percent-escape"))?;
            decoded.push((hi << 4) | lo);
            idx += 3;
        } else {
            decoded.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(decoded).map_err(|err| {
        let mut invalid = err.into_bytes();
        invalid.zeroize();
        format!("DATABASE_URL {field} is not valid UTF-8")
    })
}

fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn escape_pgpass_field(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch == '\\' || ch == ':' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn parse_single_host_port(entry: &str) -> Result<(String, Option<u16>), String> {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return Err("DATABASE_URL contains an empty host entry".into());
    }
    let (raw_host, raw_port) = if let Some(rest) = trimmed.strip_prefix('[') {
        let (addr, after) = rest
            .split_once(']')
            .ok_or_else(|| "DATABASE_URL has unclosed IPv6 host bracket".to_string())?;
        let port_part = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p)
        } else {
            return Err("DATABASE_URL has invalid trailing characters after IPv6 host".into());
        };
        (addr.to_string(), port_part)
    } else if let Some((h, p)) = trimmed.rsplit_once(':') {
        if h.contains(':') {
            return Err("DATABASE_URL IPv6 host must be enclosed in brackets".into());
        }
        (percent_decode_str(h, "host")?, Some(p))
    } else {
        (percent_decode_str(trimmed, "host")?, None)
    };

    if raw_host.trim().is_empty()
        || raw_host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("DATABASE_URL host is invalid".into());
    }
    let port = match raw_port {
        Some(p) if !p.is_empty() => {
            let parsed = p
                .parse::<u16>()
                .map_err(|_| "DATABASE_URL port must be a valid 16-bit integer".to_string())?;
            if parsed == 0 {
                return Err("DATABASE_URL port must be >= 1".into());
            }
            Some(parsed)
        }
        _ => None,
    };
    Ok((raw_host, port))
}

type HostPortList = Vec<(String, Option<u16>)>;

fn extract_multihost_authority(trimmed: &str) -> Result<(Option<HostPortList>, String), String> {
    let Some((scheme, after_scheme)) = trimmed.split_once("://") else {
        return Err("DATABASE_URL is not a valid URL".into());
    };
    if !matches!(scheme, "postgres" | "postgresql") {
        return Err("DATABASE_URL scheme must be postgres:// or postgresql://".into());
    }
    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let rest = &after_scheme[auth_end..];
    let (userinfo, host_list) = match authority.rsplit_once('@') {
        Some((ui, hl)) => (Some(ui), hl),
        None => (None, authority),
    };
    if !host_list.contains(',') {
        return Ok((None, trimmed.to_string()));
    }
    let mut parsed_hosts = Vec::new();
    for part in host_list.split(',') {
        parsed_hosts.push(parse_single_host_port(part)?);
    }
    if parsed_hosts.is_empty() {
        return Err("DATABASE_URL missing host".into());
    }
    let synthetic = match userinfo {
        Some(ui) => format!("{scheme}://{ui}@multihost.invalid{rest}"),
        None => format!("{scheme}://multihost.invalid{rest}"),
    };
    Ok((Some(parsed_hosts), synthetic))
}

fn resolve_query_ports(raw: Option<&str>) -> Result<Vec<u16>, String> {
    let Some(raw_ports) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for p in raw_ports.split(',') {
        let parsed = p
            .trim()
            .parse::<u16>()
            .map_err(|_| "DATABASE_URL port must be a valid 16-bit integer".to_string())?;
        if parsed == 0 {
            return Err("DATABASE_URL port must be >= 1".into());
        }
        out.push(parsed);
    }
    Ok(out)
}

impl PgConnectionConfig {
    /// Parse a `postgres://` or `postgresql://` connection URL (including multi-host libpq URLs)
    /// into discrete libpq fields with strict query parameter allowlisting.
    pub fn parse_database_url(raw_url: &str) -> Result<Self, String> {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
            return Err("DATABASE_URL must be non-empty".into());
        }
        reject_control_chars(trimmed, "value")?;
        let (multi_hosts, parse_target) = extract_multihost_authority(trimmed)?;
        let parsed =
            Url::parse(&parse_target).map_err(|_| "DATABASE_URL is not a valid URL".to_string())?;
        if !matches!(parsed.scheme(), "postgres" | "postgresql") {
            return Err("DATABASE_URL scheme must be postgres:// or postgresql://".into());
        }

        let mut query = BTreeMap::new();
        for (k, v) in parsed.query_pairs() {
            let val = v.into_owned();
            reject_control_chars(&val, &format!("query parameter '{k}'"))?;
            query.insert(k.into_owned(), val);
        }

        let query_ports = resolve_query_ports(query.get("port").map(String::as_str))?;

        let hosts: Vec<(String, u16)> = if let Some(mh) = multi_hosts {
            mh.into_iter()
                .enumerate()
                .map(|(idx, (h, p_opt))| {
                    let port = p_opt
                        .or_else(|| query_ports.get(idx).copied())
                        .or_else(|| query_ports.first().copied())
                        .unwrap_or(DEFAULT_PG_PORT);
                    (h, port)
                })
                .collect()
        } else {
            let single_host = match parsed.host() {
                Some(Host::Domain(domain)) => percent_decode_str(domain, "host")?,
                Some(Host::Ipv4(v4)) => v4.to_string(),
                Some(Host::Ipv6(v6)) => v6.to_string(),
                None => query
                    .get("host")
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
                    .ok_or_else(|| "DATABASE_URL missing host".to_string())?,
            };
            if single_host.trim().is_empty() {
                return Err("DATABASE_URL host must be non-empty".into());
            }
            reject_control_chars(&single_host, "host")?;
            if single_host.contains(',') {
                let mut list = Vec::new();
                for (idx, part) in single_host.split(',').enumerate() {
                    let (h, p_opt) = parse_single_host_port(part)?;
                    let port = p_opt
                        .or_else(|| query_ports.get(idx).copied())
                        .or_else(|| query_ports.first().copied())
                        .unwrap_or(DEFAULT_PG_PORT);
                    list.push((h, port));
                }
                list
            } else {
                let port = match parsed.port() {
                    Some(p) => p,
                    None => query_ports.first().copied().unwrap_or(DEFAULT_PG_PORT),
                };
                vec![(single_host, port)]
            }
        };

        let host = hosts
            .iter()
            .map(|(h, _)| h.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let port = hosts[0].1;

        let user = if !parsed.username().is_empty() {
            percent_decode_str(parsed.username(), "user")?
        } else if let Some(u) = query.get("user").filter(|s| !s.is_empty()) {
            u.clone()
        } else {
            "postgres".to_string()
        };
        reject_control_chars(&user, "user")?;

        let password = match parsed.password() {
            Some(raw_pw) => {
                let decoded = percent_decode_str(raw_pw, "password")?;
                reject_control_chars(&decoded, "password")?;
                Some(decoded)
            }
            None => query.get("password").cloned(),
        };

        let path_db = parsed.path().trim_start_matches('/');
        let database = if !path_db.is_empty() {
            percent_decode_str(path_db, "database")?
        } else if let Some(db) = query.get("dbname").filter(|s| !s.is_empty()) {
            db.clone()
        } else {
            return Err("DATABASE_URL missing database name".into());
        };
        if database.is_empty()
            || database.starts_with('-')
            || database.contains('/')
            || database.contains('=')
            || database
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err("DATABASE_URL database name is invalid".into());
        }

        let opt_param = |key: &str| {
            query
                .get(key)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };

        let sslmode = opt_param("sslmode");
        if let Some(ref mode) = sslmode {
            if !matches!(
                mode.as_str(),
                "disable" | "allow" | "prefer" | "require" | "verify-ca" | "verify-full"
            ) {
                return Err(format!("DATABASE_URL invalid sslmode '{mode}'"));
            }
        }
        let channel_binding = opt_param("channel_binding");
        if let Some(ref cb) = channel_binding {
            if !matches!(cb.as_str(), "disable" | "prefer" | "require") {
                return Err(format!("DATABASE_URL invalid channel_binding '{cb}'"));
            }
        }
        let target_session_attrs = opt_param("target_session_attrs");
        if let Some(ref tsa) = target_session_attrs {
            if !matches!(
                tsa.as_str(),
                "any" | "read-write" | "read-only" | "primary" | "standby" | "prefer-standby"
            ) {
                return Err(format!("DATABASE_URL invalid target_session_attrs '{tsa}'"));
            }
        }
        let connect_timeout = opt_param("connect_timeout");
        if let Some(ref ct) = connect_timeout {
            if ct.parse::<u32>().is_err() {
                return Err("DATABASE_URL connect_timeout must be a non-negative integer".into());
            }
        }

        Ok(Self {
            host,
            port,
            hosts,
            database,
            user,
            password,
            sslmode,
            sslrootcert: opt_param("sslrootcert"),
            sslcert: opt_param("sslcert"),
            sslkey: opt_param("sslkey"),
            channel_binding,
            target_session_attrs,
            options: opt_param("options"),
            connect_timeout,
            application_name: opt_param("application_name"),
        })
    }

    pub fn pg_host_env(&self) -> String {
        self.hosts
            .iter()
            .map(|(h, _)| h.as_str())
            .collect::<Vec<_>>()
            .join(",")
    }

    pub fn pg_port_env(&self) -> String {
        self.hosts
            .iter()
            .map(|(_, p)| p.to_string())
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Format PostgreSQL `.pgpass` entries (`host:port:database:user:password`, one line per host)
    /// with standard libpq backslash escaping for `:` and `\`.
    pub fn format_pgpass_line(&self) -> Option<String> {
        let pw = self.password.as_deref()?;
        let db = escape_pgpass_field(&self.database);
        let usr = escape_pgpass_field(&self.user);
        let esc_pw = escape_pgpass_field(pw);
        let lines: Vec<String> = self
            .hosts
            .iter()
            .map(|(h, p)| format!("{}:{p}:{db}:{usr}:{esc_pw}", escape_pgpass_field(h)))
            .collect();
        Some(lines.join("\n"))
    }
}
