//! How a URL is printed: with its secrets masked, by its origin, or as
//! written before any variable is expanded.

use super::url_origin;

/// What [`display_url`] prints for a value the `url` crate cannot parse,
/// and [`display_secret_url`] for one with no origin to print.
pub const UNPRINTABLE_URL: &str = "<unparseable URL>";

/// The last path segment of `url`, with its query and fragment cut: the
/// file name an asset URL names, safe to print because a token templated
/// into the query never reaches it.
///
/// ```
/// use anodizer_core::http::url_file_name;
/// assert_eq!(url_file_name("https://x.example/d/a.tar.gz?token=SECRET#f"), "a.tar.gz");
/// assert_eq!(url_file_name("a.zip"), "a.zip");
/// ```
pub fn url_file_name(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/').next().unwrap_or(path)
}

/// `url` as it may be printed: scheme, host, port and path, the userinfo
/// replaced with `<redacted>`, each query value replaced with `<redacted>`
/// (a parameter with no `=` is replaced whole) and a fragment replaced with
/// `<redacted>`. The value of a paging key ([`PLAIN_QUERY_KEYS`]) is kept
/// when it is a number, so a listing's `?page=2` reads as such.
///
/// For a URL the caller wrote that is not a credential (an include's
/// `from_url.url`, a git remote), possibly with `${VAR}` expanded into it,
/// printed in an error or a log line: the path names the resource, while a
/// query or the userinfo may hold a token. The URL is read by the `url`
/// crate, so a password holding `/`, `?`, `#` or a space is still masked as
/// userinfo; a value the crate cannot parse prints as [`UNPRINTABLE_URL`],
/// since a text cut where the parse would have cut it can hold half of a
/// token. A URL that is itself a credential (a webhook URL, a bot-token
/// URL) carries its secret in the path and is printed through
/// [`display_secret_url`].
///
/// ```
/// use anodizer_core::http::display_url;
/// assert_eq!(
///     display_url("https://u:p@gitlab.example.com/api/a.yaml?ref=main&private_token=glpat#x"),
///     "https://<redacted>@gitlab.example.com/api/a.yaml?ref=<redacted>&private_token=<redacted>#<redacted>"
/// );
/// assert_eq!(display_url("https://ci:ab/cd@host.example/a.yaml"), "<unparseable URL>");
/// assert_eq!(
///     display_url("https://api.example/apps?page=2&per_page=50&token=x"),
///     "https://api.example/apps?page=2&per_page=50&token=<redacted>"
/// );
/// ```
pub fn display_url(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url.trim()) else {
        return UNPRINTABLE_URL.to_string();
    };
    let Some(host) = parsed.host_str() else {
        return UNPRINTABLE_URL.to_string();
    };
    let mut shown = format!("{}://", parsed.scheme());
    if !parsed.username().is_empty() || parsed.password().is_some() {
        shown.push_str("<redacted>@");
    }
    shown.push_str(host);
    if let Some(port) = parsed.port() {
        shown.push_str(&format!(":{port}"));
    }
    // The parser adds the root path `/` to a bare origin; print it only
    // where the URL was written with it.
    let written_path = url
        .trim()
        .split_once("://")
        .is_some_and(|(_, rest)| rest.split(['?', '#']).next().unwrap_or("").contains('/'));
    if parsed.path() != "/" || written_path {
        shown.push_str(parsed.path());
    }
    if let Some(query) = parsed.query() {
        shown.push('?');
        let pairs: Vec<String> = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((key, value)) if is_plain_query_pair(key, value) => format!("{key}={value}"),
                Some((key, _)) => format!("{key}=<redacted>"),
                None if pair.is_empty() => String::new(),
                None => "<redacted>".to_string(),
            })
            .collect();
        shown.push_str(&pairs.join("&"));
    }
    if parsed.fragment().is_some_and(|f| !f.is_empty()) {
        shown.push_str("#<redacted>");
    }
    shown
}

/// The query keys a listing pages with, whose numeric value [`display_url`]
/// prints: it is a position in the listing and never a credential.
pub const PLAIN_QUERY_KEYS: &[&str] = &["page", "per_page", "limit", "offset"];

/// Whether the query pair `key=value` is a paging position: a key in
/// [`PLAIN_QUERY_KEYS`] (in any case) holding digits alone. Any other
/// value, a key the redaction treats as a credential included, is masked.
fn is_plain_query_pair(key: &str, value: &str) -> bool {
    PLAIN_QUERY_KEYS.iter().any(|k| k.eq_ignore_ascii_case(key))
        && !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
}

/// A URL as the user wrote it, before any template or `${VAR}` is
/// expanded, as it may be printed: [`display_url`] with each `{{ … }}`,
/// `{% … %}`, `${NAME}` and `$NAME` kept as written. Printed in place of a
/// URL a variable was expanded into, so the message names the variable to
/// check and never its value.
///
/// ```
/// use anodizer_core::http::display_written_url;
/// assert_eq!(
///     display_written_url("https://h.example/{{ .Env.GIST_ID }}/raw/f.md?t={{ .Env.T }}"),
///     "https://h.example/{{ .Env.GIST_ID }}/raw/f.md?t=<redacted>"
/// );
/// assert_eq!(
///     display_written_url("https://${HOST}/a.yaml"),
///     "https://${HOST}/a.yaml"
/// );
/// ```
pub fn display_written_url(written: &str) -> String {
    // A lower-case alphanumeric stand-in survives the URL parser in a host and
    // a path unchanged; the trailing `x` keeps `var1x` from matching `var10x`.
    let stand_in = |i: usize| format!("anodizervar{i}x");
    let mut spans: Vec<String> = Vec::new();
    let mut parsable = String::with_capacity(written.len());
    let mut copied = 0;
    for range in crate::template::live_block_ranges(written) {
        parsable.push_str(&written[copied..range.start]);
        spans.push(written[range.clone()].to_string());
        parsable.push_str(&stand_in(spans.len() - 1));
        copied = range.end;
    }
    parsable.push_str(&written[copied..]);
    let parsable = crate::env_expand::expand_with(&parsable, |name| {
        spans.push(format!("${{{name}}}"));
        Some(stand_in(spans.len() - 1))
    });
    let mut shown = display_url(&parsable);
    for (i, span) in spans.iter().enumerate().rev() {
        shown = shown.replace(&stand_in(i), span);
    }
    shown
}

/// A URL that is itself a credential as it may be printed: its origin,
/// `scheme://host[:port]`, and nothing else.
///
/// A Slack, Discord, Mattermost or Teams incoming-webhook URL, a generic
/// webhook `endpoint_url` and a Telegram bot URL carry their secret in the
/// path, so no part past the origin is printed, and a value that does not
/// parse, or names no host, prints as [`UNPRINTABLE_URL`]. Every message
/// that names a credential-classified URL field prints it through this.
///
/// ```
/// use anodizer_core::http::display_secret_url;
/// assert_eq!(
///     display_secret_url("https://hooks.slack.com/services/T0/B0/SECRET"),
///     "https://hooks.slack.com"
/// );
/// assert_eq!(display_secret_url("hooks.slack.com/services/T0/B0/SECRET"), "<unparseable URL>");
/// ```
pub fn display_secret_url(url: &str) -> String {
    reqwest::Url::parse(url.trim())
        .ok()
        .filter(|parsed| parsed.host_str().is_some_and(|h| !h.is_empty()))
        .map_or_else(|| UNPRINTABLE_URL.to_string(), |parsed| url_origin(&parsed))
}

/// A URL rendered from a config template, with whether the template read a
/// variable whose value can be a credential
/// ([`template::reads_a_variable_value`](crate::template::reads_a_variable_value):
/// an `Env` or `Var` value, through any filter).
///
/// Built by [`Context::render_url`](crate::context::Context::render_url) and
/// [`template::render_url`](crate::template::render_url). It has no
/// `Display`: a message prints it through [`display`](Self::display), and the
/// request takes [`as_str`](Self::as_str).
///
/// ```
/// use anodizer_core::http::RenderedUrl;
/// let plain = RenderedUrl::new("https://host.example/a.md?ref=main".into(), false);
/// assert_eq!(plain.display(), "https://host.example/a.md?ref=<redacted>");
/// let secret = RenderedUrl::new("https://host.example/glpat-x/a.md".into(), true);
/// assert_eq!(secret.display(), "https://host.example");
/// let written = RenderedUrl::rendered(
///     "https://host.example/glpat-x/a.md".into(),
///     "https://host.example/{{ .Env.TOKEN }}/a.md",
///     true,
/// );
/// assert_eq!(written.display(), "https://host.example/{{ .Env.TOKEN }}/a.md");
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct RenderedUrl {
    url: String,
    written: Option<String>,
    carries_secret: bool,
}

/// Prints the form [`RenderedUrl::display`] prints, so a `{:?}` of a struct
/// holding one shows no secret rendered into it.
impl std::fmt::Debug for RenderedUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RenderedUrl").field(&self.display()).finish()
    }
}

impl RenderedUrl {
    /// `url` as rendered, `carries_secret` when a variable that can hold a
    /// credential was rendered into it, with no template to print in its
    /// place: a URL read back from a record prints as its origin when it
    /// carries one.
    pub fn new(url: String, carries_secret: bool) -> Self {
        Self {
            url,
            written: None,
            carries_secret,
        }
    }

    /// `url` rendered from the template `written`, which is what
    /// [`display`](Self::display) prints when `carries_secret`.
    pub fn rendered(url: String, written: &str, carries_secret: bool) -> Self {
        Self {
            url,
            written: Some(written.to_string()),
            carries_secret,
        }
    }

    /// The URL to send a request to.
    pub fn as_str(&self) -> &str {
        &self.url
    }

    /// Whether a variable that can hold a credential was rendered into the
    /// URL.
    pub fn carries_secret(&self) -> bool {
        self.carries_secret
    }

    /// This URL with `edit` applied to the rendered text and to the template
    /// it was rendered from alike, carrying the same flag, so a URL built on
    /// a rendered one (a path appended, a file name joined) prints the way the
    /// rendered one does.
    ///
    /// ```
    /// use anodizer_core::http::RenderedUrl;
    /// let url = RenderedUrl::rendered("https://h.example/x".into(), "https://h.example/{{ .Env.P }}", true);
    /// let joined = url.map(|u| format!("{u}/a.tar.gz"));
    /// assert_eq!(joined.as_str(), "https://h.example/x/a.tar.gz");
    /// assert_eq!(joined.display(), "https://h.example/{{ .Env.P }}/a.tar.gz");
    /// ```
    pub fn map(&self, edit: impl Fn(&str) -> String) -> Self {
        Self {
            url: edit(&self.url),
            written: self.written.as_deref().map(&edit),
            carries_secret: self.carries_secret,
        }
    }

    /// This URL with its trailing `/` cut and `path` appended, carrying the
    /// same flag, so an endpoint built on a rendered base prints the same way
    /// the base does.
    ///
    /// ```
    /// use anodizer_core::http::RenderedUrl;
    /// let base = RenderedUrl::new("https://registry.example/".into(), false);
    /// assert_eq!(base.with_path("/v0/publish").as_str(), "https://registry.example/v0/publish");
    /// ```
    pub fn with_path(&self, path: &str) -> Self {
        self.map(|u| format!("{}{path}", u.trim_end_matches('/')))
    }

    /// `text` (a library's error, which names the URL it sent to) with
    /// every URL in it cut to its origin when this URL carries a secret, so a
    /// request built on it (`<endpoint>/<bucket>/<key>`) prints no part of the
    /// value, encoded or not. Text is returned as is otherwise.
    ///
    /// ```
    /// use anodizer_core::http::RenderedUrl;
    /// let ep = RenderedUrl::new("http://minio.example:9000/ep?sig=S3CRET".into(), true);
    /// assert_eq!(
    ///     ep.scrub("Error performing PUT http://minio.example:9000/ep?sig=S3CRET/b/k: 403"),
    ///     "Error performing PUT http://minio.example:9000 403"
    /// );
    /// ```
    pub fn scrub(&self, text: &str) -> String {
        if !self.carries_secret {
            return text.to_string();
        }
        static URL_IN_TEXT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"[A-Za-z][A-Za-z0-9+.-]*://[^\s]+").expect("valid regex")
        });
        URL_IN_TEXT
            .replace_all(text, |c: &regex::Captures<'_>| display_secret_url(&c[0]))
            .into_owned()
    }

    /// The URL as it may be printed. When a variable that can hold a
    /// credential was rendered into it: the template as written
    /// ([`display_written_url`]), or its origin alone ([`display_secret_url`])
    /// when no template is known, since the value can sit in the path.
    /// Otherwise [`display_url`].
    pub fn display(&self) -> String {
        match (&self.written, self.carries_secret) {
            (Some(written), true) => display_written_url(written),
            (None, true) => display_secret_url(&self.url),
            (_, false) => display_url(&self.url),
        }
    }
}
