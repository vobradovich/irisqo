use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, btree_map::Entry},
    fmt,
    num::NonZeroU16,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use hyper::Uri;
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use url::{Url, form_urlencoded};

use super::{ConfigError, job::parse_url};

/// The target of a `kafka` job, `kafka://{cluster}/{topic}?key={key}`.
// Only `TryFrom` (and the deserialization, which uses it) makes one, so it is always valid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KafkaUrl {
    cluster: String,
    topic: String,
    key: Option<String>,
}

impl KafkaUrl {
    /// The name of the cluster in `--kafka`.
    pub fn cluster(&self) -> &str {
        &self.cluster
    }

    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// The key of the message, decoded.
    pub fn key(&self) -> Option<&str> {
        self.key.as_deref()
    }
}

impl TryFrom<&Uri> for KafkaUrl {
    type Error = &'static str;

    fn try_from(uri: &Uri) -> Result<Self, Self::Error> {
        // the whole authority: a port or a user is not the name of a cluster
        let cluster = uri
            .authority()
            .map(|authority| authority.as_str())
            .filter(|name| is_cluster_name(name))
            .ok_or(CLUSTER_RULE)?;
        let topic = uri
            .path()
            .strip_prefix('/')
            .filter(|name| is_topic_name(name))
            .ok_or("must have one topic: 1 to 249 characters of a-z, A-Z, 0-9, . _ -")?;
        let key = uri.query().map(decode_key).transpose()?;
        Ok(Self {
            cluster: cluster.to_owned(),
            topic: topic.to_owned(),
            key,
        })
    }
}

impl TryFrom<String> for KafkaUrl {
    type Error = &'static str;

    fn try_from(url: String) -> Result<Self, Self::Error> {
        let uri = parse_url(&url)
            .filter(|uri| uri.scheme_str() == Some("kafka"))
            .ok_or("is not a kafka URL")?;
        Self::try_from(&uri)
    }
}

/// The canonical form: one target is one string, however its key was encoded.
impl fmt::Display for KafkaUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            cluster,
            topic,
            key,
        } = self;
        write!(f, "kafka://{cluster}/{topic}")?;
        match key {
            Some(key) => {
                let query = form_urlencoded::Serializer::new(String::new())
                    .append_pair("key", key)
                    .finish();
                write!(f, "?{query}")
            }
            None => Ok(()),
        }
    }
}

impl From<KafkaUrl> for String {
    fn from(url: KafkaUrl) -> Self {
        url.to_string()
    }
}

/// Whether `url` names the cluster, the topic and the key of `text`, which it was parsed from: the parser
/// drops tabs, line breaks, outer spaces, an empty port or login, resolves `..`, and a `#` ends the key.
pub(super) fn is_unrepaired(text: &str, url: &Url) -> bool {
    let target = text
        .split(['?', '#'])
        .next()
        .and_then(|target| target.split_once("://")?.1.split_once('/'));
    !text.contains(char::is_control)
        && text.trim_matches(' ') == text
        && url.fragment().is_none()
        && target.is_some_and(|(cluster, topic)| {
            cluster == url.authority() && Some(topic) == url.path().strip_prefix('/')
        })
}

/// Encoded it is up to three times longer, well within what a `Uri` holds.
const MAX_KEY: usize = 4096;

/// The key of the query `key=…`. One read as something else would send the message to another
/// partition.
fn decode_key(query: &str) -> Result<String, &'static str> {
    let encoded = query
        .strip_prefix("key=")
        .filter(|value| !value.contains('&'))
        .ok_or("of a Kafka topic takes one parameter, key (an & in it is %26)")?;
    if encoded.is_empty() {
        return Err("has an empty key: leave it out for a message without one");
    }
    let encoded = encoded.replace('+', " ");
    let key = decode_text(&encoded)?;
    if key.len() > MAX_KEY {
        return Err("has a key longer than 4096 bytes");
    }
    Ok(key.into_owned())
}

/// Percent-decodes `encoded`, refusing what a lenient decoder keeps or replaces.
pub(crate) fn decode_text(encoded: &str) -> Result<Cow<'_, str>, &'static str> {
    let is_escape = |rest: &str| {
        rest.get(..2)
            .is_some_and(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    if !encoded.split('%').skip(1).all(is_escape) {
        return Err("has a % in its key that is not %25");
    }
    percent_decode_str(encoded)
        .decode_utf8()
        .map_err(|_| "has a key that is not UTF-8 text")
}

const CLUSTER_RULE: &str = "must name a Kafka cluster: 1 to 63 characters of a-z, 0-9, . _ - that start with a letter or a digit";

fn is_cluster_name(name: &str) -> bool {
    name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
}

/// As Kafka itself has it.
fn is_topic_name(name: &str) -> bool {
    (1..=249).contains(&name.len())
        && !matches!(name, "." | "..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// `--kafka`: the file of settings of every cluster by its name,
/// `orders=/etc/irisqo/orders.properties,logs=/etc/irisqo/logs.properties`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KafkaFiles(BTreeMap<String, PathBuf>);

impl FromStr for KafkaFiles {
    type Err = String;

    fn from_str(list: &str) -> Result<Self, Self::Err> {
        let mut files = BTreeMap::new();
        for item in list.split(',').map(str::trim).filter(|i| !i.is_empty()) {
            let (name, path) = item
                .split_once('=')
                .filter(|(_, path)| !path.is_empty())
                .ok_or_else(|| format!("{item:?} is not name=path"))?;
            if !is_cluster_name(name) {
                return Err(format!("{name:?} {CLUSTER_RULE}"));
            }
            match files.entry(name.to_owned()) {
                Entry::Vacant(entry) => entry.insert(PathBuf::from(path)),
                Entry::Occupied(_) => return Err(format!("the cluster {name:?} is given twice")),
            };
        }
        Ok(Self(files))
    }
}

impl KafkaFiles {
    /// Reads the files.
    pub fn load(&self) -> Result<KafkaClusters, ConfigError> {
        self.0
            .iter()
            .map(|(name, path)| {
                let settings = std::fs::read_to_string(path)
                    .map_err(|err| err.to_string())
                    .and_then(|text| KafkaSettings::parse(&text))
                    .map_err(|err| {
                        ConfigError::new(format!("--kafka {name}={}: {err}", path.display()))
                    })?;
                Ok((name.clone(), settings))
            })
            .collect()
    }
}

/// The Kafka clusters the jobs may name.
pub type KafkaClusters = BTreeMap<String, KafkaSettings>;

/// The settings of a cluster by their names in the Java client (`client.properties`).
#[derive(Clone)]
pub struct KafkaSettings {
    values: HashMap<String, String>,
    send_limit: Duration,
}

/// Not derived: the values hold the password.
impl fmt::Debug for KafkaSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            values,
            send_limit: _,
        } = self;
        f.debug_set().entries(values.keys()).finish()
    }
}

/// What a file may set. The rest is refused: the client ignores a name it does not know, and
/// `acks` or the partitioner would change what a completed job means.
const SETTINGS: [&str; 15] = [
    "bootstrap.servers",
    "client.id",
    "security.protocol",
    "sasl.mechanism",
    "sasl.jaas.config",
    "ssl.truststore.type",
    "ssl.truststore.location",
    "ssl.keystore.type",
    "ssl.keystore.location",
    "compression.type",
    "linger.ms",
    "max.request.size",
    "max.block.ms",
    "request.timeout.ms",
    "delivery.timeout.ms",
];

/// Shorter than the defaults of the client: an attempt holds a place of the worker, and has to end
/// within `--shutdown-timeout`.
const DEFAULTS: [(&str, &str); 4] = [
    ("client.id", "irisqo"),
    ("max.block.ms", "5000"),
    ("request.timeout.ms", "5000"),
    ("delivery.timeout.ms", "10000"),
];

/// `host:port`; without a host the client takes this one.
fn is_address(address: &str) -> bool {
    address
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<NonZeroU16>().is_ok())
}

impl KafkaSettings {
    /// Reads `name=value` lines, `#` and `!` start a comment. An escape or a continued line of the
    /// Java format is refused, not read as something else. An error has no value: it may be a secret.
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let mut settings = HashMap::<String, String>::new();
        let lines = text.lines().map(str::trim).enumerate();
        for (line, text) in lines.filter(|(_, l)| !l.is_empty() && !l.starts_with(['#', '!'])) {
            let line = line + 1;
            let (name, value) = text
                .split_once('=')
                .ok_or_else(|| format!("line {line} is not name=value"))?;
            let (name, value) = (name.trim_end(), value.trim_start());
            if !SETTINGS.contains(&name) {
                return Err(format!("line {line}: {name:?} is not a setting of irisqo"));
            }
            if settings.contains_key(name) {
                return Err(format!("line {line}: {name} is given twice"));
            }
            if value.is_empty() {
                return Err(format!("line {line}: {name} is empty"));
            }
            if value.split(r"\\").any(|part| part.contains('\\')) {
                return Err(format!(
                    r"line {line}: {name} has an escape: only \\ is read, for a backslash"
                ));
            }
            settings.insert(name.to_owned(), value.replace(r"\\", r"\"));
        }
        let servers = settings
            .get("bootstrap.servers")
            .ok_or("bootstrap.servers is not set")?;
        // the client takes a port above 65535 and then drops the whole list, the right addresses too
        let mut servers = servers.split(',').map(str::trim).filter(|s| !s.is_empty());
        if !servers.all(is_address) {
            return Err(
                "bootstrap.servers has an address that is not host:port, with a port from 1 to 65535".to_owned(),
            );
        }
        let protocol = settings
            .get("security.protocol")
            .map_or_else(String::new, |protocol| protocol.to_ascii_uppercase());
        // the client passes over them, and would send the messages in plain text
        for (of_protocol, prefix, protocols) in [
            (protocol.ends_with("SSL"), "ssl.", "SSL or SASL_SSL"),
            (
                protocol.starts_with("SASL_"),
                "sasl.",
                "SASL_SSL or SASL_PLAINTEXT",
            ),
        ] {
            let set = |name: &&str| name.starts_with(prefix) && settings.contains_key(*name);
            if !of_protocol && let Some(name) = SETTINGS.into_iter().find(set) {
                return Err(format!("{name} needs security.protocol {protocols}"));
            }
        }
        for (name, value) in DEFAULTS {
            settings
                .entry(name.to_owned())
                .or_insert_with(|| value.to_owned());
        }
        for name in ["ssl.truststore.location", "ssl.keystore.location"] {
            if let Some(path) = settings.get(name) {
                std::fs::File::open(Path::new(path))
                    .map_err(|err| format!("{name} {path}: {err}"))?;
            }
        }
        let mut send_limit = Duration::from_secs(1);
        for name in ["max.block.ms", "delivery.timeout.ms"] {
            let ms = settings
                .get(name)
                .and_then(|value| value.parse().ok())
                .ok_or_else(|| format!("{name} is not a number of milliseconds"))?;
            send_limit = send_limit.saturating_add(Duration::from_millis(ms));
        }
        Ok(Self {
            values: settings,
            send_limit,
        })
    }

    /// More than the client may take for a message by its own limits.
    pub(crate) fn send_limit(&self) -> Duration {
        self.send_limit
    }

    #[cfg(feature = "kafka")]
    pub(crate) fn as_map(&self) -> &HashMap<String, String> {
        &self.values
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Result<KafkaUrl, &'static str> {
        KafkaUrl::try_from(text.to_owned())
    }

    #[test]
    fn kafka_url_reads_cluster_topic_and_key() {
        for (text, key, canonical) in [
            ("kafka://c-1/T.x_1", None, "kafka://c-1/T.x_1"),
            (
                "kafka://c-1/T.x_1?key=order-42",
                Some("order-42"),
                "kafka://c-1/T.x_1?key=order-42",
            ),
            // one key, encoded in two ways, is one URL
            (
                "KAFKA://c-1/T.x_1?key=a%20b",
                Some("a b"),
                "kafka://c-1/T.x_1?key=a+b",
            ),
            (
                "kafka://c-1/T.x_1?key=a+b",
                Some("a b"),
                "kafka://c-1/T.x_1?key=a+b",
            ),
            (
                "kafka://c-1/T.x_1?key=%2B7%23%26%3D",
                Some("+7#&="),
                "kafka://c-1/T.x_1?key=%2B7%23%26%3D",
            ),
            // a character like any other, though decoders put it for what they cannot read
            (
                "kafka://c-1/T.x_1?key=%EF%BF%BD",
                Some("\u{FFFD}"),
                "kafka://c-1/T.x_1?key=%EF%BF%BD",
            ),
            (
                "kafka://c-1/T.x_1?key=ключ",
                Some("ключ"),
                "kafka://c-1/T.x_1?key=%D0%BA%D0%BB%D1%8E%D1%87",
            ),
        ] {
            let parsed = url(text).unwrap_or_else(|err| panic!("{text}: {err}"));
            assert_eq!(
                (parsed.cluster(), parsed.topic(), parsed.key()),
                ("c-1", "T.x_1", key),
                "{text}"
            );
            assert_eq!(parsed.to_string(), canonical, "{text}");
            assert_eq!(url(canonical).as_ref(), Ok(&parsed), "{text}");
        }
    }

    #[test]
    fn kafka_url_refuses_what_would_be_lost() {
        let long = format!("kafka://c/{}", "t".repeat(250));
        for text in [
            "https://c/t",
            "kafka://",
            "kafka:c/t",
            "kafka://C/t",
            "kafka://-c/t",
            "kafka://c:9092/t",
            "kafka://user:pass@c/t",
            "kafka://c:/t",
            "kafka://@c/t",
            "kafka://:@c/t",
            "kafka://c",
            "kafka://c/",
            "kafka://c/t/x",
            "kafka://c/t/",
            "kafka://c/%74",
            long.as_str(),
            "kafka://c/t?key=",
            "kafka://c/t?key",
            "kafka://c/t?kye=1",
            "kafka://c/t?key=a&key=b",
            "kafka://c/t?key=a&x=1",
            "kafka://c/t?key=a&",
            "kafka://c/t?",
            "kafka://c/t?key=%ZZ",
            "kafka://c/t?key=100%",
            "kafka://c/t?key=%FF",
            // the parser would make another topic or key of these
            "kafka://c/a/../t",
            "kafka://c/./t",
            "kafka://c/a/%2e%2E/t",
            "kafka://c/t?key=a ",
            " kafka://c/t",
            "kafka://c/t?key=a\tb",
            "kafka://c/t\n",
            "kafka://c/t?key=order#42",
        ] {
            assert!(url(text).is_err(), "{text} parses");
        }
    }

    /// A stored URL that does not read back would fail its job when it is claimed.
    #[test]
    fn longest_key_reads_back() {
        for longest in ["/".repeat(MAX_KEY), "ю".repeat(MAX_KEY / 2)] {
            let parsed = url(&format!("kafka://c/t?key={longest}")).expect("url");
            assert_eq!(parsed.key(), Some(longest.as_str()));
            assert_eq!(url(&parsed.to_string()), Ok(parsed));
            assert!(url(&format!("kafka://c/t?key={longest}x")).is_err());
        }
    }

    #[test]
    fn kafka_files_read_names_and_paths() {
        let files: KafkaFiles = "orders=/a.properties, logs=/b=1.properties"
            .parse()
            .expect("files");
        assert_eq!(
            files.0.into_iter().collect::<Vec<_>>(),
            [
                ("logs".to_owned(), PathBuf::from("/b=1.properties")),
                ("orders".to_owned(), PathBuf::from("/a.properties")),
            ]
        );
        for bad in ["orders", "orders=", "Orders=/a", "=/a", "a=/x,a=/y"] {
            assert!(bad.parse::<KafkaFiles>().is_err(), "{bad}");
        }
    }

    #[test]
    fn kafka_settings_keep_values_over_defaults() {
        let settings = KafkaSettings::parse(
            "# a comment\n! another\n\n bootstrap.servers = b1:9092,b2:9092\nclient.id=me\n\
             security.protocol=sasl_ssl\n\
             sasl.jaas.config=X required password=\"a=b\\\\c\";\n",
        )
        .expect("settings");
        let get = |name: &str| settings.values.get(name).map(String::as_str);
        assert_eq!(get("bootstrap.servers"), Some("b1:9092,b2:9092"));
        assert_eq!(get("client.id"), Some("me"));
        assert_eq!(
            get("sasl.jaas.config"),
            Some(r#"X required password="a=b\c";"#)
        );
        assert_eq!(get("delivery.timeout.ms"), Some("10000"));
        assert_eq!(settings.send_limit(), Duration::from_secs(16));
        assert!(!format!("{settings:?}").contains("a=b"), "{settings:?}");
    }

    #[test]
    fn kafka_settings_refuse_what_they_cannot_keep() {
        for (text, expected) in [
            ("", "bootstrap.servers"),
            ("bootstrap.servers", "line 1"),
            ("bootstrap.servers=", "empty"),
            ("bootstrap.servers=no-port", "a port"),
            ("bootstrap.servers=b:9092,b:x", "a port"),
            ("bootstrap.servers=b:9092,b:0", "a port"),
            ("bootstrap.servers=b:9092,:9092", "host:port"),
            ("bootstrap.servers=b:1\nmax.block.ms=5s", "max.block.ms"),
            ("bootstrap.servers=b:1\nssl.truststore.type=PEM", "SASL_SSL"),
            (
                "bootstrap.servers=b:1\nsecurity.protocol=SASL_PLAINTEXT\nssl.keystore.type=PEM",
                "ssl.keystore.type needs",
            ),
            (
                "bootstrap.servers=b:1\nsecurity.protocol=SSL\nsasl.jaas.config=s3cr3t",
                "sasl.jaas.config needs",
            ),
            ("bootstrap.servers=b:9092,b:70000", "a port"),
            ("bootstrap.servers=b:1\nacks=1", "\"acks\""),
            ("bootstrap.servers=b:1\nno.such=1", "\"no.such\""),
            ("bootstrap.servers=b:1\nbootstrap.servers=c:1", "twice"),
            ("bootstrap.servers=b:1\nclient.id=s3cr3t\\", "client.id"),
            ("bootstrap.servers=b:1\nclient.id=\\u0041", "client.id"),
            (
                "bootstrap.servers=b:1\nsecurity.protocol=SSL\nssl.truststore.location=/no/such.pem",
                "/no/such.pem",
            ),
        ] {
            let err = KafkaSettings::parse(text).expect_err(text);
            assert!(err.contains(expected), "{text}: {err}");
            assert!(!err.contains("s3cr3t"), "{err}");
        }
    }
}
