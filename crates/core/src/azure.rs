//! Microsoft Entra ID sign-in for PostgreSQL: an access token from the Azure
//! CLI (`az account get-access-token --resource-type oss-rdbms`) is the
//! password. The user signs in to Azure with `az login`; DBForge only asks the
//! CLI for a token, never for the account's password.
//!
//! A token lasts about an hour. It is kept in memory only, never in a file,
//! and reused while it has more than five minutes left; past that, the next
//! connection asks the CLI for a new one. It is never written to a log, an
//! error or the statement console: [`Token`] prints without it.
//!
//! `az` is looked for as the dump tools are, in PATH and where Homebrew and
//! the installers put it, as a Mac app opened from the Finder has a minimal PATH.

use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::connections::model::{Auth, Connection};
use crate::dump::tools::files_in_path_and;
use crate::error::{AppError, Result};

/// What the Azure CLI is asked: a token for Azure Database for PostgreSQL and MySQL.
const ARGS: [&str; 6] = ["account", "get-access-token", "--resource-type", "oss-rdbms", "-o", "json"];

/// A token is reused while it has more than this left, in seconds.
const MARGIN: u64 = 5 * 60;

/// How long the Azure CLI may take to answer.
const AZ_TIMEOUT: Duration = Duration::from_secs(60);

/// Said when the Azure CLI isn't installed.
const MISSING: &str = "Microsoft Entra ID sign-in needs the Azure CLI. Install it and run az login.";

/// The Azure CLI's program, a script on every system.
#[cfg(not(windows))]
const AZ: &str = "az";
#[cfg(windows)]
const AZ: &str = "az.cmd";

/// Where the Azure CLI is installed besides PATH: Homebrew, Linux packages.
#[cfg(not(windows))]
const AZ_PLACES: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/home/linuxbrew/.linuxbrew/bin", "/usr/bin"];

/// Where Microsoft's installer for Windows puts it.
#[cfg(windows)]
const AZ_PLACES: &[&str] =
    &["C:/Program Files/Microsoft SDKs/Azure/CLI2/wbin", "C:/Program Files (x86)/Microsoft SDKs/Azure/CLI2/wbin"];

/// The tokens of this run of DBForge.
static TOKENS: TokenCache = TokenCache::new();

/// The password `connection` signs in with: `saved` (or typed) for a password,
/// else an access token from the Azure CLI.
pub async fn password_for(connection: &Connection, saved: Option<&str>) -> Result<Option<String>> {
    match connection.auth {
        Auth::Password => Ok(saved.map(str::to_owned)),
        Auth::AzureCli => TOKENS.get(now(), run_az).await.map(Some),
    }
}

/// Seconds since the Unix epoch.
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

/// What running the Azure CLI gave.
pub(crate) enum AzOutput {
    /// It isn't installed.
    Missing,
    /// It failed; what it said on its error output.
    Failed(String),
    /// It succeeded; what it printed, the token among it.
    Printed(String),
}

/// Asks the Azure CLI for a token.
async fn run_az() -> AzOutput {
    let Some(az) = files_in_path_and(&[AZ], AZ_PLACES).into_iter().next() else { return AzOutput::Missing };
    let mut command = Command::new(az);
    command.args(ARGS).stdin(Stdio::null()).kill_on_drop(true);
    match tokio::time::timeout(AZ_TIMEOUT, command.output()).await {
        Err(_) => AzOutput::Failed("it didn't answer within a minute".into()),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => AzOutput::Missing,
        Ok(Err(error)) => AzOutput::Failed(error.to_string()),
        Ok(Ok(output)) if output.status.success() => {
            AzOutput::Printed(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(Ok(output)) => AzOutput::Failed(String::from_utf8_lossy(&output.stderr).into_owned()),
    }
}

/// An access token and when it expires, in seconds since the Unix epoch
/// (0 when the Azure CLI didn't say: it is then used once).
#[derive(Clone)]
struct Token {
    value: String,
    expires_on: u64,
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Token").field("value", &"***").field("expires_on", &self.expires_on).finish()
    }
}

/// The token `output` holds, or why there is none.
fn token_from(output: AzOutput) -> Result<Token> {
    let printed = match output {
        AzOutput::Missing => return Err(AppError::Invalid(MISSING.into())),
        AzOutput::Failed(error) => return Err(failed(&az_message(&error))),
        AzOutput::Printed(printed) => printed,
    };
    // What it printed holds the token: no part of it goes into an error.
    let answer: Value = serde_json::from_str(&printed).map_err(|_| failed("its answer couldn't be read"))?;
    let value = answer["accessToken"].as_str().filter(|token| !token.is_empty());
    let value = value.ok_or_else(|| failed("its answer held no token"))?.to_owned();
    // `expires_on` is a number in recent versions, a string of one in older ones.
    let expires_on = match &answer["expires_on"] {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    };
    Ok(Token { value, expires_on: expires_on.unwrap_or(0) })
}

/// The error for a token the Azure CLI couldn't give, `reason` being why.
fn failed(reason: &str) -> AppError {
    AppError::Invalid(format!(
        "The Azure CLI couldn't get a Microsoft Entra ID token: {reason}. Run az login and try again."
    ))
}

/// The Azure CLI's own message from its error output: its `ERROR:` lines
/// (warnings left out), on one line, without a final period.
fn az_message(error: &str) -> String {
    let lines: Vec<&str> = error.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let errors: Vec<&str> = lines.iter().filter_map(|line| line.strip_prefix("ERROR:")).map(str::trim).collect();
    let message = if errors.is_empty() { lines.join(" ") } else { errors.join(" ") };
    let message = message.trim_end_matches('.').trim();
    if message.is_empty() { "it gave no reason".into() } else { message.into() }
}

/// The token last given, reused while it lasts. Locked while the Azure CLI
/// runs, so connections opening together ask it once.
pub(crate) struct TokenCache {
    token: Mutex<Option<Token>>,
}

impl TokenCache {
    pub(crate) const fn new() -> Self {
        Self { token: Mutex::const_new(None) }
    }

    /// The token kept, while it has more than [`MARGIN`] left at `now`;
    /// otherwise a new one from `fetch`, kept in its place.
    pub(crate) async fn get(&self, now: u64, fetch: impl AsyncFnOnce() -> AzOutput) -> Result<String> {
        let mut kept = self.token.lock().await;
        if let Some(token) = kept.as_ref().filter(|token| token.expires_on > now.saturating_add(MARGIN)) {
            return Ok(token.value.clone());
        }
        let token = token_from(fetch().await)?;
        let value = token.value.clone();
        *kept = Some(token);
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn printed(token: &str, expires_on: Value) -> AzOutput {
        let answer = serde_json::json!({
            "accessToken": token,
            "expiresOn": "2027-01-15 10:00:00.000000",
            "expires_on": expires_on,
            "subscription": "00000000-0000-0000-0000-000000000000",
            "tenant": "11111111-1111-1111-1111-111111111111",
            "tokenType": "Bearer",
        });
        AzOutput::Printed(answer.to_string())
    }

    /// Gets a token from `cache` at `now`, counting the Azure CLI's runs in `runs`.
    async fn get(cache: &TokenCache, now: u64, runs: &AtomicUsize, output: AzOutput) -> Result<String> {
        cache
            .get(now, async || {
                runs.fetch_add(1, Ordering::SeqCst);
                output
            })
            .await
    }

    #[test]
    fn reads_the_token_and_when_it_expires() {
        let token = token_from(printed("eyJ0eXAi.first", serde_json::json!(NOW + 3600))).unwrap();
        assert_eq!((token.value.as_str(), token.expires_on), ("eyJ0eXAi.first", NOW + 3600));
        let older = token_from(printed("eyJ0eXAi.first", serde_json::json!((NOW + 60).to_string()))).unwrap();
        assert_eq!(older.expires_on, NOW + 60, "older versions give it as a string");
        let unsaid = token_from(printed("eyJ0eXAi.first", Value::Null)).unwrap();
        assert_eq!(unsaid.expires_on, 0, "used once when it doesn't say");
    }

    #[tokio::test]
    async fn a_token_is_reused_while_more_than_five_minutes_are_left() {
        let (cache, runs) = (TokenCache::new(), AtomicUsize::new(0));
        let first = get(&cache, NOW, &runs, printed("first", serde_json::json!(NOW + 3600))).await.unwrap();
        assert_eq!(first, "first");
        let later = NOW + 3600 - MARGIN - 1;
        let again = get(&cache, later, &runs, printed("second", serde_json::json!(NOW + 7200))).await.unwrap();
        assert_eq!((again.as_str(), runs.load(Ordering::SeqCst)), ("first", 1));
    }

    #[tokio::test]
    async fn a_token_about_to_expire_is_fetched_again() {
        let (cache, runs) = (TokenCache::new(), AtomicUsize::new(0));
        get(&cache, NOW, &runs, printed("first", serde_json::json!(NOW + 3600))).await.unwrap();
        let near = NOW + 3600 - MARGIN;
        let renewed = get(&cache, near, &runs, printed("second", serde_json::json!(near + 3600))).await.unwrap();
        assert_eq!((renewed.as_str(), runs.load(Ordering::SeqCst)), ("second", 2));
        let unsaid = get(&cache, near, &runs, printed("third", Value::Null)).await.unwrap();
        assert_eq!(unsaid, "second", "the second still lasts an hour");
    }

    #[tokio::test]
    async fn a_token_whose_expiry_is_unknown_is_not_reused() {
        let (cache, runs) = (TokenCache::new(), AtomicUsize::new(0));
        get(&cache, NOW, &runs, printed("first", Value::Null)).await.unwrap();
        let next = get(&cache, NOW, &runs, printed("second", Value::Null)).await.unwrap();
        assert_eq!((next.as_str(), runs.load(Ordering::SeqCst)), ("second", 2));
    }

    #[test]
    fn without_the_azure_cli_says_to_install_it() {
        assert_eq!(
            token_from(AzOutput::Missing).unwrap_err().to_string(),
            "Microsoft Entra ID sign-in needs the Azure CLI. Install it and run az login."
        );
    }

    #[test]
    fn a_failing_azure_cli_is_quoted() {
        let stderr = "WARNING: A new version is available.\nERROR: Please run 'az login' to setup account.\n";
        assert_eq!(
            token_from(AzOutput::Failed(stderr.into())).unwrap_err().to_string(),
            "The Azure CLI couldn't get a Microsoft Entra ID token: Please run 'az login' to setup account. Run az login and try again."
        );
        let plain = token_from(AzOutput::Failed("AADSTS700082: The refresh token has expired\n".into()));
        assert_eq!(
            plain.unwrap_err().to_string(),
            "The Azure CLI couldn't get a Microsoft Entra ID token: AADSTS700082: The refresh token has expired. Run az login and try again."
        );
    }

    #[tokio::test]
    async fn a_failure_keeps_no_token_and_the_next_connection_asks_again() {
        let (cache, runs) = (TokenCache::new(), AtomicUsize::new(0));
        let failure = get(&cache, NOW, &runs, AzOutput::Failed("ERROR: no account".into())).await;
        assert!(failure.is_err());
        let next = get(&cache, NOW, &runs, printed("first", serde_json::json!(NOW + 3600))).await.unwrap();
        assert_eq!((next.as_str(), runs.load(Ordering::SeqCst)), ("first", 2));
    }

    #[test]
    fn the_token_never_shows() {
        let secret = "eyJ0eXAi.s3cret-token";
        let token = token_from(printed(secret, serde_json::json!(NOW))).unwrap();
        assert!(!format!("{token:?}").contains(secret));
        // An answer that can't be used says so without repeating it.
        let unusable = [
            AzOutput::Printed(format!(r#"{{"accessToken": "{secret}""#)),
            AzOutput::Printed(format!(r#"{{"token": "{secret}"}}"#)),
            AzOutput::Printed(format!(r#"{{"accessToken": ["{secret}"]}}"#)),
        ];
        for output in unusable {
            let error = token_from(output).unwrap_err().to_string();
            assert!(!error.contains("s3cret"), "{error}");
            assert!(error.starts_with("The Azure CLI couldn't get a Microsoft Entra ID token: "), "{error}");
        }
    }

    #[tokio::test]
    async fn a_password_connection_signs_in_with_its_password() {
        let connection: Connection = serde_json::from_str(
            r#"{"id":"a","name":"n","engine":"postgres","environment":null,"host":"h","port":5432,"database":"","username":""}"#,
        )
        .unwrap();
        assert_eq!(password_for(&connection, Some("pw")).await.unwrap().as_deref(), Some("pw"));
        assert_eq!(password_for(&connection, None).await.unwrap(), None);
    }
}
