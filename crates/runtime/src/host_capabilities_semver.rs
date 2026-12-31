//! Pure-Rust SemVer range parser and comparator (`wasm32-clean`) for
//! `crates/runtime/src/host_capabilities.rs`.
use std::cmp::Ordering;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<String>,
}

impl ParsedSemVer {
    fn parse(raw: &str) -> Result<Self, String> {
        Self::parse_partial(raw).map(|(v, _)| v)
    }

    fn parse_partial(raw: &str) -> Result<(Self, u8), String> {
        let trimmed = raw.trim().trim_start_matches('v');
        if trimmed.is_empty() {
            return Err("empty version".into());
        }
        let no_build = trimmed.split('+').next().unwrap_or(trimmed);
        let (core, pre) = match no_build.split_once('-') {
            Some((c, p)) => {
                if p.is_empty()
                    || p.split('.').any(|ident| {
                        ident.is_empty()
                            || !ident
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    })
                {
                    return Err(format!("invalid prerelease in '{raw}'"));
                }
                (c, Some(p.to_owned()))
            }
            None => (no_build, None),
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.is_empty()
            || parts.len() > 3
            || (parts.len() < 3 && pre.is_some())
            || parts
                .iter()
                .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(format!("invalid semver '{raw}'"));
        }
        let major = parts[0]
            .parse::<u64>()
            .map_err(|_| format!("invalid semver major in '{raw}'"))?;
        let minor = if parts.len() >= 2 {
            parts[1]
                .parse::<u64>()
                .map_err(|_| format!("invalid semver minor in '{raw}'"))?
        } else {
            0
        };
        let patch = if parts.len() == 3 {
            parts[2]
                .parse::<u64>()
                .map_err(|_| format!("invalid semver patch in '{raw}'"))?
        } else {
            0
        };
        Ok((
            Self {
                major,
                minor,
                patch,
                pre,
            },
            parts.len() as u8,
        ))
    }
}

fn cmp_prerelease(a: &str, b: &str) -> Ordering {
    let mut ai = a.split('.');
    let mut bi = b.split('.');
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(pa), Some(pb)) => {
                let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => pa.cmp(pb),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

impl Ord for ParsedSemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => cmp_prerelease(a, b),
            })
    }
}

impl PartialOrd for ParsedSemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Evaluate npm/Cargo-style SemVer ranges (`^`, `~`, `>=`, `<=`, `>`, `<`, `=`,
/// `*`, space/comma AND clauses, `||` OR clauses) for independent contract
/// versions (pure Rust, `wasm32-clean`).
pub fn contract_version_satisfies(version: &str, range: &str) -> Result<bool, String> {
    let ver = ParsedSemVer::parse(version)?;
    let trimmed = range.trim();
    if trimmed.is_empty() {
        return Err("contract range must not be empty".into());
    }
    if trimmed == "*" {
        return Ok(ver.pre.is_none());
    }
    let mut has_clause = false;
    let mut matched_any = false;
    for or_clause in trimmed.split("||") {
        let clause = or_clause.trim();
        if clause.is_empty() {
            return Err(format!("empty OR clause in range '{range}'"));
        }
        has_clause = true;
        let mut all_ok = true;
        let mut has_token = false;
        let mut prerelease_opted_in = ver.pre.is_none();
        for token in clause
            .split(|c: char| c.is_ascii_whitespace() || c == ',')
            .filter(|t| !t.is_empty())
        {
            has_token = true;
            let (matched, opt_in) = matches_comparator(&ver, token)?;
            if opt_in {
                prerelease_opted_in = true;
            }
            if !matched {
                all_ok = false;
            }
        }
        if !has_token {
            return Err(format!("empty comparator in range '{range}'"));
        }
        if all_ok && prerelease_opted_in {
            matched_any = true;
        }
    }
    if !has_clause {
        return Err(format!("empty range '{range}'"));
    }
    Ok(matched_any)
}

pub(super) fn validate_semver_range(range: &str) -> Result<(), String> {
    contract_version_satisfies("0.0.0", range).map(|_| ())
}

fn same_core_prerelease(ver: &ParsedSemVer, base: &ParsedSemVer) -> bool {
    base.pre.is_some()
        && ver.major == base.major
        && ver.minor == base.minor
        && ver.patch == base.patch
}

fn next_bound(base: &ParsedSemVer, precision: u8) -> Result<ParsedSemVer, String> {
    let (major, minor, patch) = match precision {
        1 => (
            base.major.checked_add(1).ok_or("semver major overflow")?,
            0,
            0,
        ),
        2 => (
            base.major,
            base.minor.checked_add(1).ok_or("semver minor overflow")?,
            0,
        ),
        _ => (
            base.major,
            base.minor,
            base.patch.checked_add(1).ok_or("semver patch overflow")?,
        ),
    };
    Ok(ParsedSemVer {
        major,
        minor,
        patch,
        pre: None,
    })
}

fn below_core(ver: &ParsedSemVer, bound: &ParsedSemVer) -> bool {
    (ver.major, ver.minor, ver.patch) < (bound.major, bound.minor, bound.patch)
}

fn matches_comparator(ver: &ParsedSemVer, comp: &str) -> Result<(bool, bool), String> {
    if matches!(comp, "*" | "x" | "X") {
        return Ok((true, false));
    }
    if let Some(rest) = comp.strip_prefix(">=") {
        let (base, _) = ParsedSemVer::parse_partial(rest)?;
        return Ok((ver >= &base, same_core_prerelease(ver, &base)));
    }
    if let Some(rest) = comp.strip_prefix("<=") {
        let (base, prec) = ParsedSemVer::parse_partial(rest)?;
        let ok = if prec < 3 {
            below_core(ver, &next_bound(&base, prec)?)
        } else {
            ver <= &base
        };
        return Ok((ok, same_core_prerelease(ver, &base)));
    }
    if let Some(rest) = comp.strip_prefix('>') {
        let (base, prec) = ParsedSemVer::parse_partial(rest)?;
        let ok = if prec < 3 {
            ver >= &next_bound(&base, prec)?
        } else {
            ver > &base
        };
        return Ok((ok, same_core_prerelease(ver, &base)));
    }
    if let Some(rest) = comp.strip_prefix('<') {
        let (base, prec) = ParsedSemVer::parse_partial(rest)?;
        let ok = if prec < 3 {
            below_core(ver, &base)
        } else {
            ver < &base
        };
        return Ok((ok, same_core_prerelease(ver, &base)));
    }
    if let Some(rest) = comp.strip_prefix('^') {
        let (base, prec) = ParsedSemVer::parse_partial(rest)?;
        let upper_prec = if base.major > 0 || prec == 1 {
            1
        } else if base.minor > 0 || prec == 2 {
            2
        } else {
            3
        };
        let upper = next_bound(&base, upper_prec)?;
        return Ok((
            ver >= &base && below_core(ver, &upper),
            same_core_prerelease(ver, &base),
        ));
    }
    if let Some(rest) = comp.strip_prefix('~') {
        let (base, prec) = ParsedSemVer::parse_partial(rest)?;
        let upper_prec = if prec == 1 { 1 } else { 2 };
        let upper = next_bound(&base, upper_prec)?;
        return Ok((
            ver >= &base && below_core(ver, &upper),
            same_core_prerelease(ver, &base),
        ));
    }
    let rest = comp.strip_prefix('=').unwrap_or(comp);
    let (base, prec) = ParsedSemVer::parse_partial(rest)?;
    let ok = if prec < 3 {
        let upper = next_bound(&base, prec)?;
        ver >= &base && below_core(ver, &upper)
    } else {
        ver == &base
    };
    Ok((ok, same_core_prerelease(ver, &base)))
}
