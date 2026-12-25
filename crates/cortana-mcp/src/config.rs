use std::{collections::BTreeMap, fmt, path::PathBuf, time::Duration};

use crate::{glob, names::ServerName, policy};

/// Everything the application passes in. The crate reads no config files or environment
/// variables.
///
/// The default has no servers, relative file names, and the default limits. Applications
/// normally replace the paths with ones under their data directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpConfig {
    /// Enabled servers in config order.
    pub servers: Vec<ServerConfig>,
    /// Catalog cache of each server's tools. Holds no secrets. Defaults to `mcp-catalog.json`.
    pub catalog_path: PathBuf,
    /// Persisted tool, resource, and site approvals. Defaults to `mcp-approvals.json`.
    pub approvals_path: PathBuf,
    /// Directory for binary resource contents. Defaults to `mcp-resources`.
    pub resources_dir: PathBuf,
    /// Private directory for recent tool-result images. Defaults to `mcp-images`.
    pub images_dir: PathBuf,
    /// OAuth logins of HTTP servers, keyed by the authorization server's issuer and then by
    /// server name. Holds secrets, so it is written with mode 0600 and its directory with mode
    /// 0700. Defaults to `mcp-credentials.json`.
    pub credentials_path: PathBuf,
    /// Maximum characters of one result returned to the model. Defaults to 20,000.
    pub max_result_chars: usize,
    /// Maximum natively mounted tools per topic. Defaults to 16.
    pub max_mounted: usize,
    /// Maximum recent MCP tool-result images per call and per model request. Defaults to 3.
    /// Set to 0 to disable saving and attaching images.
    pub max_images: usize,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            catalog_path: "mcp-catalog.json".into(),
            approvals_path: "mcp-approvals.json".into(),
            resources_dir: "mcp-resources".into(),
            images_dir: "mcp-images".into(),
            credentials_path: "mcp-credentials.json".into(),
            max_result_chars: 20_000,
            max_mounted: 16,
            max_images: 3,
        }
    }
}

/// One owner-configured MCP server.
///
/// There is no `Default`: a server has no sensible default name or transport. Use
/// [`ServerConfig::new`] to fill every other field with its default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerConfig {
    /// Validated server name, the prefix of every tool identifier.
    pub name: ServerName,
    /// How to reach the server.
    pub transport: Transport,
    /// Owner-written one-line purpose shown in the catalog.
    pub description: Option<String>,
    /// Which of the server's tools are visible and callable.
    pub filter: ToolFilter,
    /// When calls need the owner's approval.
    pub policy: ServerPolicy,
    /// Enable site approvals, browser policy defaults, and tracking of the reported page.
    /// Tool calls on the server then run one at a time, except while one waits for the owner.
    /// Defaults to false.
    pub sites: bool,
    /// Expose resources and resource templates. Defaults to true.
    pub resources: bool,
    /// Expose prompts. Defaults to true.
    pub prompts: bool,
    /// Allow per-topic native mounting of this server's tools. Defaults to false.
    pub mount: bool,
    /// Globs over original tool names of visible tools registered natively at startup,
    /// beside the meta-tools, from the cached schema. Defaults to empty.
    pub always_load: Vec<String>,
    /// Limit for starting or connecting, negotiating, and listing the catalog. Defaults to 30 s.
    pub startup_timeout: Duration,
    /// Fixed limit for one tool call, resource read, prompt, or resource listing; progress
    /// notifications do not extend it. Defaults to 300 s.
    pub call_timeout: Duration,
    /// How long an unused connection stays open. `None` keeps it open. Defaults to 10 minutes.
    pub idle_timeout: Option<Duration>,
    /// Dedicated isolated browser routing for subagent runs in `isolated` browser mode.
    pub isolated_browser: IsolatedBrowser,
    /// Strip Playwright extension environment variables when spawning this stdio server.
    pub(crate) scrub_extension_env: bool,
}

/// Companion browser transport used when an isolated run accesses a site-enabled server.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum IsolatedBrowser {
    /// Reuse the server's own transport.
    #[default]
    Inherit,
    /// Spawn a dedicated companion server with an ephemeral catalog and scrubbed extension env.
    Companion(Transport),
    /// Fail closed with an actionable diagnostic; never fall back to the shared primary server.
    Unavailable(String),
}

impl ServerConfig {
    /// Creates a server with the given name and transport and every other field at its default.
    pub fn new(name: ServerName, transport: Transport) -> Self {
        Self {
            name,
            transport,
            description: None,
            filter: ToolFilter::default(),
            policy: ServerPolicy::default(),
            sites: false,
            resources: true,
            prompts: true,
            mount: false,
            always_load: Vec::new(),
            startup_timeout: Duration::from_secs(30),
            call_timeout: Duration::from_secs(300),
            idle_timeout: Some(Duration::from_secs(10 * 60)),
            isolated_browser: IsolatedBrowser::Inherit,
            scrub_extension_env: false,
        }
    }

    /// Applies the configured tool filter and built-in exclusions for site-enabled servers.
    pub(crate) fn allows_tool(&self, tool: &str) -> bool {
        self.filter.allows(tool) && !(self.sites && policy::is_browser_excluded(tool))
    }
}

/// How to reach a server.
///
/// `Debug` prints environment variable and header names but not their values, which are often
/// secrets.
#[derive(Clone, PartialEq, Eq)]
pub enum Transport {
    /// A local process speaking MCP over stdin and stdout.
    Stdio {
        /// Executable path or name on PATH.
        command: PathBuf,
        /// Arguments passed to the executable.
        args: Vec<String>,
        /// Extra environment variables for the process.
        env: BTreeMap<String, String>,
        /// Working directory. `None` inherits the application's.
        cwd: Option<PathBuf>,
    },
    /// A remote server speaking MCP over Streamable HTTP.
    Http {
        /// The MCP endpoint, an `http` or `https` URL.
        url: String,
        /// Headers sent with every request, such as `Authorization = "Bearer …"`.
        headers: BTreeMap<String, String>,
        /// How Cortana obtains credentials beyond `headers`.
        auth: HttpAuth,
    },
}

/// How Cortana authenticates to an HTTP server beyond its static headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum HttpAuth {
    /// Only the configured headers.
    #[default]
    None,
    /// OAuth 2.1 with PKCE. The owner logs in once; tokens are stored in
    /// [`McpConfig::credentials_path`] and refreshed automatically.
    OAuth {
        /// A client registered with the authorization server in advance. `None` registers
        /// one dynamically at each login.
        client_id: Option<String>,
        /// Where the authorization server sends the browser after login. `None` listens on
        /// `http://127.0.0.1:<random port>/callback` during the login.
        redirect_uri: Option<String>,
    },
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio {
                command,
                args,
                env,
                cwd,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env", &env.keys().collect::<Vec<_>>())
                .field("cwd", cwd)
                .finish(),
            Self::Http { url, headers, auth } => f
                .debug_struct("Http")
                .field("url", url)
                .field("headers", &headers.keys().collect::<Vec<_>>())
                .field("auth", auth)
                .finish(),
        }
    }
}

/// Which of a server's tools are visible and callable, by original MCP tool name.
///
/// A filtered-out tool is neither listed nor callable. The default allows every tool, up to
/// 100.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolFilter {
    /// Globs of tools to keep. Empty keeps every tool.
    pub include: Vec<String>,
    /// Globs of tools to drop. Takes precedence over `include`.
    pub exclude: Vec<String>,
    /// Most tools kept after filtering. Extra tools are dropped in name order. Defaults to 100.
    pub max_tools: usize,
}

impl Default for ToolFilter {
    fn default() -> Self {
        Self {
            include: Vec::new(),
            exclude: Vec::new(),
            max_tools: 100,
        }
    }
}

impl ToolFilter {
    /// Whether the include and exclude globs keep `tool`. `max_tools` applies to the whole
    /// list, so it is not checked here.
    pub fn allows(&self, tool: &str) -> bool {
        let hit = |patterns: &[String]| patterns.iter().any(|pattern| glob::matches(pattern, tool));
        !hit(&self.exclude) && (self.include.is_empty() || hit(&self.include))
    }
}

/// When calls to a server need the owner's approval.
///
/// The default asks, except for read-only tools that do not reach the open world.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerPolicy {
    /// Decision when no other rule applies. Defaults to asking.
    pub approval: ApprovalDefault,
    /// Run read-only tools that do not reach the open world without asking. Defaults to true.
    pub trust_read_only: bool,
    /// Globs of tools that never need approval.
    pub allow: Vec<String>,
    /// Globs of tools that always need approval. Take precedence over `allow`.
    pub ask: Vec<String>,
}

impl Default for ServerPolicy {
    fn default() -> Self {
        Self {
            approval: ApprovalDefault::Ask,
            trust_read_only: true,
            allow: Vec::new(),
            ask: Vec::new(),
        }
    }
}

/// A server's decision when no other rule applies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ApprovalDefault {
    /// Ask the owner.
    #[default]
    Ask,
    /// Run without asking.
    Allow,
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
