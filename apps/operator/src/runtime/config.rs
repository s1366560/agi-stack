//! CLI and environment-variable configuration parser for `agistack-operator run`.

use std::net::SocketAddr;

use crate::controllers::DEFAULT_BACKUP_TOOLS_IMAGE;

pub const DEFAULT_METRICS_BIND: &str = "0.0.0.0:8081";
pub const DEFAULT_LEASE_NAME: &str = "agistack-operator-leader";
pub const DEFAULT_LEASE_NAMESPACE: &str = "default";

/// Parsed runtime configuration for `agistack-operator run`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorRunConfig {
    pub watch_namespace: Option<String>,
    pub metrics_bind: SocketAddr,
    pub leader_election: bool,
    pub lease_name: String,
    pub lease_namespace: String,
    pub holder_id: String,
    pub default_backup_tools_image: String,
}

/// Result of parsing `agistack-operator run` arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunParseOutcome {
    Run(OperatorRunConfig),
    Help,
}

fn non_empty_env<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_bool_str(raw: &str, source: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        other => Err(format!(
            "invalid boolean value '{other}' for {source} (expected true/false or 1/0)"
        )),
    }
}

fn take_non_empty_flag_value(
    args: &[String],
    idx: &mut usize,
    flag: &str,
) -> Result<String, String> {
    *idx += 1;
    let raw = args
        .get(*idx)
        .ok_or_else(|| format!("missing value for {flag}"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{flag} value must be non-empty"));
    }
    Ok(trimmed.to_string())
}

fn require_non_empty_inline(raw: &str, flag: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{flag} value must be non-empty"));
    }
    Ok(trimmed.to_string())
}

/// Parse `agistack-operator run` CLI arguments with environment variable fallbacks.
pub fn parse_run_args_with_lookup<F>(args: &[String], lookup: F) -> Result<RunParseOutcome, String>
where
    F: Fn(&str) -> Option<String>,
{
    let mut watch_namespace = non_empty_env(&lookup, "AGISTACK_OPERATOR_WATCH_NAMESPACE");
    let mut metrics_bind_raw = non_empty_env(&lookup, "AGISTACK_OPERATOR_METRICS_BIND")
        .unwrap_or_else(|| DEFAULT_METRICS_BIND.to_string());
    let mut leader_election = match non_empty_env(&lookup, "AGISTACK_OPERATOR_LEADER_ELECTION") {
        Some(raw) => parse_bool_str(&raw, "AGISTACK_OPERATOR_LEADER_ELECTION")?,
        None => false,
    };
    let mut lease_name = non_empty_env(&lookup, "AGISTACK_OPERATOR_LEASE_NAME")
        .unwrap_or_else(|| DEFAULT_LEASE_NAME.to_string());
    let mut lease_namespace = non_empty_env(&lookup, "AGISTACK_OPERATOR_LEASE_NAMESPACE")
        .or_else(|| non_empty_env(&lookup, "POD_NAMESPACE"))
        .unwrap_or_else(|| DEFAULT_LEASE_NAMESPACE.to_string());
    let mut holder_id = non_empty_env(&lookup, "AGISTACK_OPERATOR_HOLDER_ID")
        .or_else(|| non_empty_env(&lookup, "POD_NAME"))
        .unwrap_or_else(|| format!("agistack-operator-{}", uuid::Uuid::new_v4()));
    let mut default_backup_tools_image =
        non_empty_env(&lookup, "AGISTACK_OPERATOR_BACKUP_TOOLS_IMAGE")
            .unwrap_or_else(|| DEFAULT_BACKUP_TOOLS_IMAGE.to_string());

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if matches!(arg, "-h" | "--help") {
            return Ok(RunParseOutcome::Help);
        } else if arg == "--watch-namespace" {
            watch_namespace = Some(take_non_empty_flag_value(
                args,
                &mut idx,
                "--watch-namespace",
            )?);
        } else if let Some(val) = arg.strip_prefix("--watch-namespace=") {
            watch_namespace = Some(require_non_empty_inline(val, "--watch-namespace")?);
        } else if arg == "--metrics-bind" {
            metrics_bind_raw = take_non_empty_flag_value(args, &mut idx, "--metrics-bind")?;
        } else if let Some(val) = arg.strip_prefix("--metrics-bind=") {
            metrics_bind_raw = require_non_empty_inline(val, "--metrics-bind")?;
        } else if arg == "--leader-election" {
            leader_election = true;
        } else if let Some(val) = arg.strip_prefix("--leader-election=") {
            leader_election = parse_bool_str(val, "--leader-election")?;
        } else if arg == "--lease-name" {
            lease_name = take_non_empty_flag_value(args, &mut idx, "--lease-name")?;
        } else if let Some(val) = arg.strip_prefix("--lease-name=") {
            lease_name = require_non_empty_inline(val, "--lease-name")?;
        } else if arg == "--lease-namespace" {
            lease_namespace = take_non_empty_flag_value(args, &mut idx, "--lease-namespace")?;
        } else if let Some(val) = arg.strip_prefix("--lease-namespace=") {
            lease_namespace = require_non_empty_inline(val, "--lease-namespace")?;
        } else if arg == "--holder-id" {
            holder_id = take_non_empty_flag_value(args, &mut idx, "--holder-id")?;
        } else if let Some(val) = arg.strip_prefix("--holder-id=") {
            holder_id = require_non_empty_inline(val, "--holder-id")?;
        } else if arg == "--default-backup-tools-image" {
            default_backup_tools_image =
                take_non_empty_flag_value(args, &mut idx, "--default-backup-tools-image")?;
        } else if let Some(val) = arg.strip_prefix("--default-backup-tools-image=") {
            default_backup_tools_image =
                require_non_empty_inline(val, "--default-backup-tools-image")?;
        } else {
            return Err(format!("unknown flag '{arg}' for `run` subcommand"));
        }
        idx += 1;
    }

    let metrics_bind: SocketAddr = metrics_bind_raw
        .parse()
        .map_err(|err| format!("invalid --metrics-bind address '{metrics_bind_raw}': {err}"))?;

    Ok(RunParseOutcome::Run(OperatorRunConfig {
        watch_namespace,
        metrics_bind,
        leader_election,
        lease_name,
        lease_namespace,
        holder_id,
        default_backup_tools_image,
    }))
}
