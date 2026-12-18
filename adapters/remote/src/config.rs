use anyhow::{Result, bail, ensure};
use std::collections::BTreeMap;
use std::path::PathBuf;
use url::Url;

/// All routing decisions come from the local operator. Headers, OAuth fields
/// and MCP clientInfo never select an executable, registry or access profile.
pub struct Config {
    pub core: PathBuf,
    pub data_root: Option<PathBuf>,
    pub client: String,
    pub max_access: String,
    pub origin: String,
    pub redirect_uri: String,
    pub port: u16,
    pub panel_events: bool,
    pub gemini_log: bool,
    pub gemini_state: Option<PathBuf>,
}

impl Config {
    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut options = BTreeMap::new();
        let mut panel_events = false;
        let mut gemini_log = false;
        while let Some(key) = args.next() {
            if key == "--gemini-log" {
                ensure!(!gemini_log, "Duplicate diagnostics option.");
                gemini_log = true;
                continue;
            }
            if key == "--panel-events" {
                ensure!(!panel_events, "Duplicate panel option.");
                panel_events = true;
                continue;
            }
            ensure!(
                matches!(
                    key.as_str(),
                    "--core"
                        | "--data-root"
                        | "--gemini-state"
                        | "--client"
                        | "--max-access"
                        | "--origin"
                        | "--redirect-uri"
                        | "--port"
                ),
                "Unknown remote option."
            );
            let Some(value) = args.next() else {
                bail!("Missing option value.")
            };
            ensure!(
                !value.is_empty()
                    && !value.starts_with("--")
                    && options.insert(key, value).is_none(),
                "Invalid or duplicate option."
            );
        }
        let core = PathBuf::from(options.remove("--core").unwrap_or_default());
        let data_root = options.remove("--data-root").map(PathBuf::from);
        ensure!(
            core.is_absolute()
                && core.is_file()
                && data_root.as_ref().is_none_or(|path| path.is_absolute()),
            "Use an absolute Core executable and registry path."
        );
        let max_access = options
            .remove("--max-access")
            .unwrap_or_else(|| "read-only".to_owned());
        ensure!(
            matches!(max_access.as_str(), "read-only" | "edit" | "sandboxed-exec"),
            "Invalid access level."
        );
        let client = options.remove("--client").unwrap_or_default();
        ensure!(
            client.len() <= 40
                && !matches!(client.as_str(), "local" | "gateway")
                && client
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_lowercase)
                && client
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "Invalid or reserved remote profile."
        );
        let port = options
            .remove("--port")
            .unwrap_or_else(|| "41746".into())
            .parse::<u16>()?;
        let origin = options.remove("--origin").unwrap_or_default();
        let public = https(&origin)?;
        ensure!(
            public.path() == "/" && public.query().is_none(),
            "Use a public HTTPS origin without a path."
        );
        let origin = public.origin().ascii_serialization();
        let redirect_uri = options.remove("--redirect-uri").unwrap_or_default();
        if !redirect_uri.is_empty() || client != "gemini" {
            let redirect = https(&redirect_uri)?;
            ensure!(
                redirect_uri == redirect.as_str()
                    && !redirect
                        .query_pairs()
                        .any(|(key, _)| matches!(key.as_ref(), "state" | "code" | "error" | "iss")),
                "Use the exact registered HTTPS redirect URI."
            );
            ensure!(
                client != "gemini" || google_callback(&redirect_uri),
                "Use the exact Google OAuth redirect URI."
            );
        }
        ensure!(
            !gemini_log || (panel_events && client == "gemini"),
            "Gemini diagnostics require the Gemini desktop profile."
        );
        let gemini_state = options.remove("--gemini-state").map(PathBuf::from);
        if let Some(path) = &gemini_state {
            ensure!(
                panel_events
                    && client == "gemini"
                    && redirect_uri.is_empty()
                    && path.is_absolute()
                    && path.file_name().is_some()
                    && data_root
                        .as_ref()
                        .is_some_and(|root| !path.starts_with(root)),
                "Saved links require a separate local file and Gemini automatic registration."
            );
        }
        Ok(Self {
            core,
            data_root,
            client,
            max_access,
            origin,
            redirect_uri,
            port,
            panel_events,
            gemini_log,
            gemini_state,
        })
    }

    pub fn dynamic(&self) -> bool {
        self.client == "gemini" && self.redirect_uri.is_empty()
    }

    pub fn resource(&self) -> String {
        format!("{}/mcp", self.origin)
    }
}

pub const GOOGLE_ORIGINS: [&str; 3] = [
    "https://oauth-redirect.googleusercontent.com",
    "https://oauth-redirect-test.googleusercontent.com",
    "https://oauth-redirect-sandbox.googleusercontent.com",
];

pub fn google_callback(value: &str) -> bool {
    // Registration accepts only the documented Google callback families.
    // Authorization and token exchange then compare the entire URI exactly.
    value.len() <= 2048
        && GOOGLE_ORIGINS.iter().any(|origin| {
            value.strip_prefix(origin).is_some_and(|path| {
                ["/r/", "/a/"].iter().any(|prefix| {
                    path.strip_prefix(prefix).is_some_and(|id| {
                        !id.is_empty()
                            && !matches!(id, "." | "..")
                            && id
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"-_~.".contains(&c))
                    })
                })
            })
        })
}

fn https(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| anyhow::anyhow!("Invalid HTTPS URL."))?;
    ensure!(
        value.len() <= 2048
            && value.is_ascii()
            && !value.contains(['*', '\\', '@'])
            && !value.bytes().any(|v| v <= 32 || v == 127)
            && url.scheme() == "https"
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "Use a specific HTTPS URL without credentials or fragments."
    );
    Ok(url)
}
