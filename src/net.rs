//! DNS and HTTP. Every lookup goes to Quad9, over DNS-over-TLS (port 853) or, where that port is blocked,
//! DNS-over-HTTPS.
use std::error::Error;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use hickory_resolver::TokioResolver;
use hickory_resolver::config::{NameServerConfig, ResolveHosts, ResolverConfig};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::rr::{Name, RData};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tracing::{debug, info, warn};

use crate::config::DnsMode;
use crate::targets::{is_internal_name, is_public};

pub const USER_AGENT: &str = "scanbot (+https://github.com/TheDyXer/scanbot)"; // DB-IP rejects requests without one
const QUAD9: [Ipv4Addr; 2] = [Ipv4Addr::new(9, 9, 9, 9), Ipv4Addr::new(149, 112, 112, 112)];
const PROBE_HOST: &str = "discord.com"; // Looked up at startup to see which transport works
const PROBE_LIFETIME: Duration = Duration::from_secs(3); // What a blocked transport gets before the next is tried
const LIFETIME: Duration = Duration::from_secs(5);

/// The address is private or local, so it is never contacted.
#[derive(Debug, PartialEq, Eq)]
pub struct Blocked;

/// The innermost cause of an error: reqwest's own message only says "error sending request for url".
pub fn reason(error: &dyn Error) -> String {
    let mut error = error;
    while let Some(source) = error.source() {
        error = source;
    }
    error.to_string()
}

#[derive(Clone)]
pub struct Dns(TokioResolver);

impl Dns {
    fn new(https: bool) -> Self {
        // With their addresses given here, dns.quad9.net itself is never looked up through the system's resolver
        let servers = QUAD9.map(|ip| {
            let name: Arc<str> = "dns.quad9.net".into();
            if https { NameServerConfig::https(ip.into(), name, None) } else { NameServerConfig::tls(ip.into(), name) }
        });
        let config = ResolverConfig::from_parts(None, vec![], servers.to_vec());
        let mut builder = TokioResolver::builder_with_config(config, TokioRuntimeProvider::default());
        let options = builder.options_mut();
        options.use_hosts_file = ResolveHosts::Never;
        options.cache_size = 8192;
        options.timeout = PROBE_LIFETIME;
        Self(builder.build().expect("the DNS settings are fixed"))
    }

    /// The transport that works from this network. "auto" tries TLS, then HTTPS; "dot" and "doh" only that one.
    /// Fails, naming every reason, if none answers.
    pub async fn choose(mode: DnsMode) -> Result<Self, String> {
        let label = |https| if https { "Quad9 over HTTPS (port 443)" } else { "Quad9 over TLS (port 853)" };
        let transports: &[bool] = match mode {
            DnsMode::Auto => &[false, true],
            DnsMode::Dot => &[false],
            DnsMode::Doh => &[true],
        };
        let mut failures: Vec<String> = Vec::new();
        for &https in transports {
            let dns = Self::new(https);
            let problem = match timeout(PROBE_LIFETIME, dns.addresses(PROBE_HOST)).await {
                Ok(Ok(found)) if !found.is_empty() => {
                    match failures.first() {
                        Some(failure) => warn!("{failure}; using {} instead.", label(https)),
                        None => info!("DNS goes through {}.", label(https)),
                    }
                    return Ok(dns);
                }
                Ok(Ok(_)) => format!("no address for {PROBE_HOST}"),
                Ok(Err(e)) => e,
                Err(_) => format!("no answer within {} s", PROBE_LIFETIME.as_secs()),
            };
            failures.push(format!("{}: {problem}", label(https)));
        }
        let hint = match mode {
            DnsMode::Auto => "Is this machine (or, with Docker, its containers) cut off from the internet?",
            _ => "DNS_TRANSPORT allows no fallback; set it to auto to try the other transport too.",
        };
        Err(format!("DNS lookups failed, so the bot can't reach Discord. {}. {hint}", failures.join("; ")))
    }

    /// A resolver for the tests, which only use addresses.
    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self::new(false)
    }

    /// A name's IPv4 addresses; none if it doesn't exist.
    async fn addresses(&self, host: &str) -> Result<Vec<Ipv4Addr>, String> {
        let mut name = Name::from_ascii(host).map_err(|e| e.to_string())?;
        name.set_fqdn(true);
        match timeout(LIFETIME, self.0.ipv4_lookup(name)).await {
            Err(_) => Err("the lookup timed out".to_string()),
            Ok(Err(e)) if e.is_no_records_found() || e.is_nx_domain() => Ok(vec![]),
            Ok(Err(e)) => Err(e.to_string()),
            Ok(Ok(answer)) => Ok(answer
                .answers()
                .iter()
                .filter_map(|record| if let RData::A(a) = &record.data { Some(a.0) } else { None })
                .collect()),
        }
    }

    /// Where a Java server's name points: its SRV record's target and port, or the name itself and the default port.
    pub async fn minecraft_srv(&self, host: &str, lifetime: Duration) -> Option<(String, u16)> {
        let mut name = Name::from_ascii(format!("_minecraft._tcp.{host}")).ok()?;
        name.set_fqdn(true);
        match timeout(lifetime, self.0.srv_lookup(name)).await.ok()? {
            Err(e) if e.is_no_records_found() || e.is_nx_domain() => Some((host.to_string(), 25565)),
            Err(_) => None,
            Ok(answer) => answer
                .answers()
                .iter()
                .filter_map(|record| if let RData::SRV(srv) = &record.data { Some(srv) } else { None })
                .min_by_key(|srv| srv.priority)
                .map(|srv| (srv.target.to_ascii().trim_end_matches('.').to_string(), srv.port)),
        }
    }

    /// The address to connect to for a host. None if the name doesn't resolve (never guessed at), Blocked if it points
    /// at (or is) something private.
    pub async fn public_address(&self, host: &str) -> Result<Option<Ipv4Addr>, Blocked> {
        let addresses = match host.parse() {
            Ok(ip) => vec![ip],
            Err(_) if is_internal_name(host) => return Err(Blocked),
            Err(_) => self.addresses(host).await.unwrap_or_default(),
        };
        if addresses.iter().all(|ip| is_public(*ip)) { Ok(addresses.first().copied()) } else { Err(Blocked) }
    }

    /// For everything that reaches the internet by name: lookups go to Quad9, and requests say what they come from.
    pub fn http_client(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .dns_resolver(Arc::new(self.clone()))
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(10))
            .no_proxy()
            .build()
            .expect("the HTTP client's settings are fixed")
    }
}

impl reqwest::dns::Resolve for Dns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let dns = self.clone();
        Box::pin(async move {
            let host = name.as_str();
            match dns.addresses(host).await {
                Ok(found) if !found.is_empty() => {
                    Ok(Box::new(found.into_iter().map(|ip| SocketAddr::new(IpAddr::V4(ip), 0))) as _)
                }
                Ok(_) => Err(format!("Could not resolve {host}: it has no address").into()),
                Err(e) => Err(format!("Could not resolve {host}: {e}").into()),
            }
        })
    }
}

/// For the pinger and gluetun's control server. The only client that doesn't use Quad9: their name ("gluetun") only
/// exists in Docker's own DNS.
pub fn local_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().expect("the HTTP client's settings are fixed")
}

const GATEWAY: &str = "gateway.discord.gg";

/// serenity looks up Discord's gateway through the system's resolver and offers no way to change that. So it connects to
/// this relay on the loopback interface, which finds the gateway through Quad9 and does the TLS. Returns the relay's URL.
pub async fn gateway_relay(dns: Dns) -> io::Result<String> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let url = format!("ws://{}", listener.local_addr()?);
    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    // rustls prefers aws-lc over ring, but every other crate here uses ring
    #[expect(deprecated)]
    let tls = ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let tls = TlsConnector::from(Arc::new(tls));
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                sleep(Duration::from_secs(1)).await; // Out of open files, for one: trying again at once would spin
                continue;
            };
            let (dns, tls) = (dns.clone(), tls.clone());
            tokio::spawn(async move {
                if let Err(e) = relay(client, &dns, &tls).await {
                    // serenity sees its connection close, and tries again
                    debug!("The connection to Discord's gateway ended: {e}");
                }
            });
        }
    });
    Ok(url)
}

/// Reads an HTTP request's head and returns everything read so far, with its Host header replaced.
pub async fn read_head(client: &mut (impl AsyncReadExt + Unpin), host: &str) -> io::Result<Vec<u8>> {
    let mut read = Vec::new();
    let end = loop {
        if let Some(end) = read.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        if read.len() > 16_384 || client.read_buf(&mut read).await? == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    };
    let head = String::from_utf8_lossy(&read[..end]);
    let lines: Vec<String> =
        head.split("\r\n")
            .map(|line| {
                if line.to_ascii_lowercase().starts_with("host:") { format!("Host: {host}") } else { line.to_string() }
            })
            .collect();
    Ok([lines.join("\r\n").as_bytes(), &read[end..]].concat())
}

async fn relay(mut client: TcpStream, dns: &Dns, tls: &TlsConnector) -> io::Result<()> {
    let head = read_head(&mut client, GATEWAY).await?;
    let addresses = dns.addresses(GATEWAY).await.map_err(io::Error::other)?;
    let addresses: Vec<SocketAddr> = addresses.into_iter().map(|ip| (ip, 443).into()).collect();
    let name = ServerName::try_from(GATEWAY).map_err(io::Error::other)?;
    let connect = async { tls.connect(name, TcpStream::connect(&addresses[..]).await?).await };
    let mut server = timeout(Duration::from_secs(10), connect).await??;
    server.write_all(&head).await?;
    tokio::io::copy_bidirectional(&mut client, &mut server).await?;
    Ok(())
}

/// For the installer: which way DNS can leave this container. 0: port 853 works, 1: only 443, 2: neither.
pub async fn dns_check() -> u8 {
    for (code, port) in [(0, 853), (1, 443)] {
        if let Ok(Ok(_)) = timeout(Duration::from_secs(5), TcpStream::connect((QUAD9[0], port))).await {
            return code;
        }
    }
    2
}
