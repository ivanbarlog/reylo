//! Amazon Aurora DSQL's login: its password is a short-lived IAM token, a presigned request (SigV4,
//! service `dsql`) to the cluster's own endpoint, which the connection regenerates each time it
//! opens. A URL that names a DSQL endpoint and carries no password gets one here, from the standard
//! credential chain: the environment, the shared credentials and config files, and for what those
//! cannot read directly (SSO, assumed roles, a `credential_process`) the AWS CLI's own
//! `aws configure export-credentials`. A password the URL carries is a token generated elsewhere
//! and is used as it is. A token is never logged and never written to disk.
//!
//! The signer is written here over ring, which TLS already links, instead of the AWS SDK's
//! signing and credential crates: those add the Smithy runtime and an HTTP client to a binary
//! that signs one request shape.

use ring::{digest, hmac};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// How long a token is good for, which only has to cover the connect: the CLI's default.
const EXPIRES: u32 = 900;

/// The SHA-256 of an empty body, the payload hash of a request signed for its query alone.
const EMPTY_BODY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The role whose connections are administrators, which signs with `DbConnectAdmin`.
pub const ADMIN: &str = "admin";

#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_key: String,
    pub secret_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").field("access_key", &"…").field("secret_key", &"…").finish()
    }
}

/// The region of a DSQL cluster's endpoint, `<id>.dsql.<region>.on.aws`, which is what names the
/// cluster to Reylo: a host with no password that has this shape is signed for.
pub fn region(host: &str) -> Option<&str> {
    let host = host.strip_suffix('.').unwrap_or(host);
    let rest = host.strip_suffix(".on.aws")?;
    let (id, rest) = rest.split_once('.')?;
    let (service, region) = rest.split_once('.')?;
    let service_ok = service == "dsql" || service.strip_prefix("dsql-").is_some_and(|stage| !stage.is_empty() && stage.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    let id_ok = !id.is_empty() && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let region_ok = !region.is_empty() && !region.contains('.') && region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    (service_ok && id_ok && region_ok).then_some(region)
}

/// The token for `host` as `user` signs it at `now` (seconds since the epoch): `DbConnectAdmin` for
/// the `admin` role, `DbConnect` for any other.
pub fn token(host: &str, region: &str, user: &str, credentials: &Credentials, now: u64) -> String {
    let action = if user == ADMIN { "DbConnectAdmin" } else { "DbConnect" };
    presign(host, region, action, credentials, now, EXPIRES)
}

fn presign(host: &str, region: &str, action: &str, credentials: &Credentials, now: u64, expires: u32) -> String {
    let (date, stamp) = timestamp(now);
    let scope = format!("{date}/{region}/dsql/aws4_request");
    let mut query: BTreeMap<&str, String> = BTreeMap::new();
    query.insert("Action", action.to_string());
    query.insert("X-Amz-Algorithm", "AWS4-HMAC-SHA256".to_string());
    query.insert("X-Amz-Credential", format!("{}/{scope}", credentials.access_key));
    query.insert("X-Amz-Date", stamp.clone());
    query.insert("X-Amz-Expires", expires.to_string());
    query.insert("X-Amz-SignedHeaders", "host".to_string());
    let canonical_query = |query: &BTreeMap<&str, String>| query.iter().map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect::<Vec<_>>().join("&");
    // A session token is signed with the rest of the query.
    let mut signed = query.clone();
    if let Some(session) = &credentials.session_token {
        signed.insert("X-Amz-Security-Token", session.clone());
    }
    let request = format!("GET\n/\n{}\nhost:{host}\n\nhost\n{EMPTY_BODY}", canonical_query(&signed));
    let to_sign = format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}", hex(digest::digest(&digest::SHA256, request.as_bytes()).as_ref()));
    let mut key = hmac_of(format!("AWS4{}", credentials.secret_key).as_bytes(), date.as_bytes());
    for part in [region, "dsql", "aws4_request"] {
        key = hmac_of(&key, part.as_bytes());
    }
    let signature = hex(&hmac_of(&key, to_sign.as_bytes()));
    // Written as the AWS CLI writes a token: the session token after the other settings.
    let mut token = format!("{host}/?{}", canonical_query(&query));
    if let Some(session) = &credentials.session_token {
        token.push_str(&format!("&X-Amz-Security-Token={}", encode(session)));
    }
    token.push_str(&format!("&X-Amz-Signature={signature}"));
    token
}

/// The headers that sign a request to DSQL's control plane (`dsql.<region>.api.aws`) at `now`: its
/// `x-amz-date`, its session token where there is one, and its `authorization`. `query` is the
/// request's query string, its names and values unencoded.
pub fn sign_request(method: &str, host: &str, path: &str, query: &[(&str, &str)], body: &str, region: &str, credentials: &Credentials, now: u64) -> Vec<(String, String)> {
    let (date, stamp) = timestamp(now);
    let scope = format!("{date}/{region}/dsql/aws4_request");
    let payload = hex(digest::digest(&digest::SHA256, body.as_bytes()).as_ref());
    let mut headers: BTreeMap<&str, String> = BTreeMap::new();
    headers.insert("host", host.to_string());
    headers.insert("x-amz-date", stamp.clone());
    if let Some(session) = &credentials.session_token {
        headers.insert("x-amz-security-token", session.clone());
    }
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{}\n", v.trim())).collect();
    let signed_headers = headers.keys().copied().collect::<Vec<_>>().join(";");
    let path: String = path.split('/').map(encode).collect::<Vec<_>>().join("/");
    let mut query: Vec<(String, String)> = query.iter().map(|(k, v)| (encode(k), encode(v))).collect();
    query.sort();
    let query = query.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
    let request = format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload}");
    let to_sign = format!("AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}", hex(digest::digest(&digest::SHA256, request.as_bytes()).as_ref()));
    let mut key = hmac_of(format!("AWS4{}", credentials.secret_key).as_bytes(), date.as_bytes());
    for part in [region, "dsql", "aws4_request"] {
        key = hmac_of(&key, part.as_bytes());
    }
    let signature = hex(&hmac_of(&key, to_sign.as_bytes()));
    let mut out = vec![("x-amz-date".to_string(), stamp)];
    if let Some(session) = &credentials.session_token {
        out.push(("x-amz-security-token".to_string(), session.clone()));
    }
    out.push(("authorization".to_string(), format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}", credentials.access_key)));
    out
}

fn hmac_of(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data).as_ref().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SigV4's URI encoding: everything but the unreserved characters, in upper-case hex.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `(YYYYMMDD, YYYYMMDDTHHMMSSZ)` for a time in seconds since the epoch, UTC.
fn timestamp(seconds: u64) -> (String, String) {
    let days = (seconds / 86_400) as i64;
    let rest = seconds % 86_400;
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let date = format!("{year:04}{month:02}{day:02}");
    let stamp = format!("{date}T{:02}{:02}{:02}Z", rest / 3_600, rest % 3_600 / 60, rest % 60);
    (date, stamp)
}

/// A token for `host`, signed now with the credentials the chain finds, or what to fix.
pub fn token_now(host: &str, region: &str, user: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let credentials = credentials(env)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    Ok(token(host, region, user, &credentials, now))
}

/// The credentials of the standard chain, in its order: the environment's keys, the profile's
/// static keys in the shared files, and then the AWS CLI's answer for the profile.
pub fn credentials(env: &dyn Fn(&str) -> Option<String>) -> Result<Credentials, String> {
    let env = |key: &str| env(key).filter(|v| !v.is_empty());
    if let (Some(access_key), Some(secret_key)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return Ok(Credentials { access_key, secret_key, session_token: env("AWS_SESSION_TOKEN") });
    }
    let profile = env("AWS_PROFILE").or_else(|| env("AWS_DEFAULT_PROFILE")).unwrap_or_else(|| "default".to_string());
    if let Some(found) = shared_files(&profile, &env) {
        return Ok(found);
    }
    exported(&profile).map_err(|why| format!("no AWS credentials for the DSQL cluster: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or AWS_PROFILE to a profile (`aws sso login` for an SSO one), or put a token in the URL's password; {why}"))
}

fn shared_files(profile: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<Credentials> {
    let home = env("HOME").or_else(|| env("USERPROFILE"));
    let credentials = env("AWS_SHARED_CREDENTIALS_FILE").or_else(|| home.as_ref().map(|h| format!("{h}/.aws/credentials")))?;
    let config = env("AWS_CONFIG_FILE").or_else(|| home.as_ref().map(|h| format!("{h}/.aws/config")));
    let from = |path: &str, section: &str| {
        let text = std::fs::read_to_string(path).ok()?;
        let keys = ini(&text).remove(section)?;
        Some(Credentials { access_key: keys.get("aws_access_key_id")?.clone(), secret_key: keys.get("aws_secret_access_key")?.clone(), session_token: keys.get("aws_session_token").cloned() })
    };
    from(&credentials, profile).or_else(|| {
        let section = if profile == "default" { "default".to_string() } else { format!("profile {profile}") };
        config.and_then(|path| from(&path, &section))
    })
}

/// A shared file's sections, each by its name with its settings.
fn ini(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let name = name.trim().to_string();
            sections.entry(name.clone()).or_default();
            current = Some(name);
        } else if let (Some(section), Some((key, value))) = (&current, line.split_once('=')) {
            sections.entry(section.clone()).or_default().insert(key.trim().to_lowercase(), value.trim().to_string());
        }
    }
    sections
}

/// What `aws configure export-credentials --profile <profile> --format process` prints: the CLI
/// resolves SSO, assumed roles and credential processes, which this crate leaves to it.
fn exported(profile: &str) -> Result<Credentials, String> {
    let output = std::process::Command::new("aws").args(["configure", "export-credentials", "--format", "process", "--profile", profile]).output().map_err(|e| format!("the AWS CLI could not be run to read profile {profile}: {e}"))?;
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`aws configure export-credentials --profile {profile}` failed: {}", why.lines().next().unwrap_or("no message")));
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|e| format!("the AWS CLI's credentials for profile {profile} are no JSON: {e}"))?;
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).map(String::from);
    Ok(Credentials { access_key: text("AccessKeyId").ok_or("the AWS CLI gave no AccessKeyId")?, secret_key: text("SecretAccessKey").ok_or("the AWS CLI gave no SecretAccessKey")?, session_token: text("SessionToken") })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed() -> Credentials {
        // AWS's documentation example keys: no account's.
        Credentials { access_key: "AKIDEXAMPLE".into(), secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(), session_token: None }
    }

    #[test]
    fn an_endpoint_names_its_region() {
        assert_eq!(region("abcdefghijklmnopqrstuvwxyz.dsql.eu-central-1.on.aws"), Some("eu-central-1"));
        assert_eq!(region("abcdefghijklmnopqrstuvwxyz.dsql.us-east-1.on.aws."), Some("us-east-1"));
        assert_eq!(region("abc123.dsql-gamma.us-east-2.on.aws"), Some("us-east-2"));
        for other in ["localhost", "db.example.com", "abc.dsql.us-east-1.example.com", "abc.dsqlx.us-east-1.on.aws", "dsql.us-east-1.on.aws", "a.b.dsql.us-east-1.on.aws", "ABC.dsql.us-east-1.on.aws", "abc.rds.us-east-1.on.aws"] {
            assert_eq!(region(other), None, "{other}");
        }
    }

    #[test]
    fn times_are_written_as_sigv4_writes_them() {
        assert_eq!(timestamp(0), ("19700101".into(), "19700101T000000Z".into()));
        assert_eq!(timestamp(1_795_901_267), ("20261128".into(), "20261128T212747Z".into()));
        // A leap day.
        assert_eq!(timestamp(1_709_210_096), ("20240229".into(), "20240229T123456Z".into()));
    }

    #[test]
    fn a_token_has_the_shape_the_cluster_reads() {
        let host = "abcdefghijklmnopqrstuvwxyz.dsql.eu-central-1.on.aws";
        let admin = token(host, "eu-central-1", "admin", &fixed(), 1_795_901_267);
        assert!(admin.starts_with(&format!("{host}/?Action=DbConnectAdmin&X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIDEXAMPLE%2F20261128%2Feu-central-1%2Fdsql%2Faws4_request&X-Amz-Date=20261128T212747Z&X-Amz-Expires=900&X-Amz-SignedHeaders=host&X-Amz-Signature=")), "{admin}");
        // The signature the AWS CLI's algorithm gives these keys at this second, which a token
        // from `aws dsql generate-db-connect-admin-auth-token` was checked against once.
        assert!(admin.ends_with("&X-Amz-Signature=a10d9163923abf14a9e2b6a5447b2274e0819c5d349db125e61ad1dd4cf790e9"), "{admin}");
        assert!(token(host, "eu-central-1", "app", &fixed(), 1_795_901_267).starts_with(&format!("{host}/?Action=DbConnect&")));
        let session = Credentials { session_token: Some("a+b/c=".into()), ..fixed() };
        let with_session = token(host, "eu-central-1", "app", &session, 1_795_901_267);
        assert!(with_session.contains("&X-Amz-Security-Token=a%2Bb%2Fc%3D&X-Amz-Signature=39cec9b528a71c1bf1cbc3fb148b4d3bd5986903188bbfcc28c916a3e2ccd735"), "{with_session}");
    }

    #[test]
    fn a_token_is_the_same_for_the_same_second_and_another_for_another_key() {
        let host = "abc.dsql.us-east-1.on.aws";
        let one = token(host, "us-east-1", "admin", &fixed(), 100);
        assert_eq!(one, token(host, "us-east-1", "admin", &fixed(), 100));
        assert_ne!(one, token(host, "us-east-1", "admin", &fixed(), 101));
        assert_ne!(one, token(host, "us-east-1", "admin", &Credentials { secret_key: "other".into(), ..fixed() }, 100));
    }

    #[test]
    fn a_control_plane_request_is_signed_in_its_headers() {
        let headers = sign_request("GET", "dsql.eu-central-1.api.aws", "/cluster/abc", &[], "", "eu-central-1", &fixed(), 1_795_901_267);
        assert_eq!(headers[0], ("x-amz-date".to_string(), "20261128T212747Z".to_string()));
        assert_eq!(
            headers[1].1,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20261128/eu-central-1/dsql/aws4_request, SignedHeaders=host;x-amz-date, Signature=b47f4eb0d07be652c006da891be84060d0f38b5d2e738d0b0650daf0cb49815e"
        );
    }

    #[test]
    fn the_shared_files_are_read_by_section() {
        let text = "# a comment\n[default]\naws_access_key_id = AK1\naws_secret_access_key=S1\n\n[profile dev]\naws_access_key_id = AK2\naws_secret_access_key = S2\naws_session_token = T2\n";
        let sections = ini(text);
        assert_eq!(sections["default"]["aws_access_key_id"], "AK1");
        assert_eq!(sections["profile dev"]["aws_session_token"], "T2");
    }

    #[test]
    fn credentials_never_print() {
        let shown = format!("{:?}", Credentials { session_token: Some("tok".into()), ..fixed() });
        assert!(!shown.contains("AKIDEXAMPLE") && !shown.contains("wJalr") && !shown.contains("tok"), "{shown}");
    }
}
