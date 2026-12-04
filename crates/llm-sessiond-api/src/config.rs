//! Data only: safe to validate in clients without importing any runtime module.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::{Map, Value};

use crate::schema::record;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LaunchOptions {
    pub executable: Option<String>,
    pub prefix_args: Option<Vec<String>>,
    pub cwd: Option<String>,
    pub stop_deadline_ms: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DaemonConfig {
    pub token: String,
    pub port: u16,
    pub launch: LaunchOptions,
    pub harnesses: Option<BTreeMap<String, LaunchOptions>>,
}

/// The configuration is invalid; private details are never reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigError;

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("config")
    }
}

impl std::error::Error for ConfigError {}

pub fn daemon_config(value: &Value) -> Result<DaemonConfig, ConfigError> {
    let config = record(value).map_err(|_| ConfigError)?;
    if config
        .keys()
        .any(|key| !matches!(key.as_str(), "token" | "port" | "launch" | "harnesses"))
    {
        return Err(ConfigError);
    }
    let token = match config.get("token") {
        Some(Value::String(token)) if is_token(token) => token,
        _ => return Err(ConfigError),
    };
    let default_port = Value::Number(3000.into());
    // Absent and null both mean the default (daemon-config.md: «отсутствие/null → 3000»).
    let configured_port = config
        .get("port")
        .filter(|value| !value.is_null())
        .unwrap_or(&default_port);
    let port = match integer(configured_port) {
        Some(port) if (0.0..=65535.0).contains(&port) => port as u16,
        _ => return Err(ConfigError),
    };
    let launch = launch_options(config.get("launch").filter(|value| !value.is_null()))?;
    let harnesses = config.get("harnesses").map(|harnesses| {
        let mut options = BTreeMap::new();
        for (id, value) in record(harnesses).map_err(|_| ConfigError)? {
            options.insert(id.clone(), launch_options(Some(value))?);
        }
        Ok(options)
    });
    Ok(DaemonConfig {
        token: token.clone(),
        port,
        launch,
        harnesses: harnesses.transpose()?,
    })
}

fn launch_options(value: Option<&Value>) -> Result<LaunchOptions, ConfigError> {
    let empty = Map::new();
    let launch = match value {
        None => &empty,
        Some(value) => record(value).map_err(|_| ConfigError)?,
    };
    if launch.keys().any(|key| {
        !matches!(
            key.as_str(),
            "executable" | "prefixArgs" | "cwd" | "stopDeadlineMs"
        )
    }) {
        return Err(ConfigError);
    }
    Ok(LaunchOptions {
        executable: text_option(launch.get("executable"))?,
        prefix_args: string_args(launch.get("prefixArgs"))?,
        cwd: text_option(launch.get("cwd"))?,
        stop_deadline_ms: deadline(launch.get("stopDeadlineMs"))?,
    })
}

fn text_option(value: Option<&Value>) -> Result<Option<String>, ConfigError> {
    match value {
        None => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(_) => Err(ConfigError),
    }
}

fn string_args(value: Option<&Value>) -> Result<Option<Vec<String>>, ConfigError> {
    match value {
        None => Ok(None),
        Some(Value::Array(args)) => args
            .iter()
            .map(|arg| arg.as_str().map(str::to_owned).ok_or(ConfigError))
            .collect::<Result<Vec<String>, ConfigError>>()
            .map(Some),
        Some(_) => Err(ConfigError),
    }
}

fn deadline(value: Option<&Value>) -> Result<Option<f64>, ConfigError> {
    // JSON numbers are always finite; only a positive one is a deadline.
    match value {
        None => Ok(None),
        Some(value) => value
            .as_f64()
            .filter(|deadline| *deadline > 0.0)
            .map(Some)
            .ok_or(ConfigError),
    }
}

/// JavaScript `Number.isInteger`: whole floats count as integers.
fn integer(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) if number.is_f64() => {
            number.as_f64().filter(|number| number.fract() == 0.0)
        }
        Value::Number(number) => number.as_f64(),
        _ => None,
    }
}

fn is_token(token: &str) -> bool {
    (32..=256).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
