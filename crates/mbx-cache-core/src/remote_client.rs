//! The HTTP clients the remote cache backends send their requests with.

use std::time::Duration;
use url::Url;

/// A client for requests to `destination`, without the read timeout, which
/// not every caller wants.
///
/// Plain HTTP is accepted with a credential only on loopback, where it never
/// leaves the machine. reqwest has no such exception for `HTTP_PROXY` and
/// `ALL_PROXY`: unless `NO_PROXY` names the host, it would send the request,
/// credential included, to the proxy. So such a client uses no proxy.
pub(crate) fn client_builder(
    destination: &Url,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder()
        .connect_timeout(crate::reachability::connect_timeout(
            connect_timeout,
            read_timeout,
        ))
        .redirect(reqwest::redirect::Policy::none());
    if is_loopback_http(destination) {
        builder.no_proxy()
    } else {
        builder
    }
}

/// Whether `url` is plain HTTP to this machine.
pub(crate) fn is_loopback_http(url: &Url) -> bool {
    url.scheme() == "http"
        && url
            .host_str()
            .is_some_and(crate::remote_oci::is_loopback_host)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_oci::OciRemoteCache;
    use crate::{
        OciRemoteCacheConfig, RemoteCacheClient, RemoteCacheConfig, S3Compression,
        S3ConditionalWrites, S3Credentials, S3RemoteCacheConfig,
    };
    use std::net::TcpListener;

    const CHILD: &str = "MBX_TEST_LOOPBACK_PROXY_CHILD";
    const TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn only_plain_http_to_this_machine_is_loopback_http() {
        for url in [
            "http://localhost:3000",
            "http://LOCALHOST",
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
        ] {
            assert!(is_loopback_http(&url.parse().unwrap()), "{url}");
        }
        for url in [
            "https://localhost",
            "http://cache.example",
            "http://10.0.0.1",
        ] {
            assert!(!is_loopback_http(&url.parse().unwrap()), "{url}");
        }
    }

    /// The proxy variables are read from the environment, so the requests are
    /// made in a child process that has them set.
    #[test]
    fn loopback_remotes_ignore_proxy_variables() {
        if std::env::var_os(CHILD).is_some() {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(ask_loopback_remotes());
            return;
        }
        let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let address = format!("http://{}", proxy.local_addr().unwrap());
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "remote_client::tests::loopback_remotes_ignore_proxy_variables",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("HTTP_PROXY", &address)
            .env("http_proxy", &address)
            .env("ALL_PROXY", &address)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("REQUEST_METHOD")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the child ran no test"
        );
        assert!(proxy.accept().is_err(), "a request reached the proxy");
    }

    async fn ask_loopback_remotes() {
        let mut server = mockito::Server::new_async().await;
        let url: Url = server.url().parse().unwrap();

        let capabilities = server
            .mock("GET", "/v1/capabilities")
            .match_header("authorization", "Bearer secret")
            .with_status(404)
            .expect_at_least(1)
            .create_async()
            .await;
        let http = RemoteCacheClient::new(RemoteCacheConfig {
            base_url: url.clone(),
            namespace: "acme".into(),
            token: Some("secret".into()),
            token_file: None,
            oidc_audience: None,
            connect_timeout: TIMEOUT,
            read_timeout: TIMEOUT,
            download_timeout: TIMEOUT,
            retries: 0,
        })
        .unwrap();
        // Only where the request arrives matters, not what is made of it.
        let _ = http.check_connection().await;
        capabilities.assert_async().await;

        // With the bucket in the host the name is no longer `localhost`, but
        // the requests must still go to this machine and not to the proxy.
        let mut endpoint = url.clone();
        endpoint.set_host(Some("localhost")).unwrap();
        for (endpoint, force_path_style, path) in [
            (
                url.clone(),
                None,
                "/cache-bucket/acme/v1/connectivity-probe",
            ),
            (endpoint, Some(false), "/acme/v1/connectivity-probe"),
        ] {
            let probe = server
                .mock("GET", path)
                .with_status(404)
                .expect(1)
                .create_async()
                .await;
            let s3 = RemoteCacheClient::new_s3(S3RemoteCacheConfig {
                bucket: "cache-bucket".into(),
                prefix: String::new(),
                namespace: "acme".into(),
                region: "us-east-1".into(),
                endpoint: Some(endpoint),
                force_path_style,
                conditional_writes: S3ConditionalWrites::default(),
                compression: S3Compression::default(),
                compression_level: 3,
                credentials: Some(S3Credentials {
                    access_key_id: "key".into(),
                    secret_access_key: "secret".into(),
                    session_token: None,
                }),
                connect_timeout: TIMEOUT,
                read_timeout: TIMEOUT,
                download_timeout: TIMEOUT,
                retries: 0,
            })
            .unwrap();
            s3.check_connection().await.unwrap();
            probe.assert_async().await;
        }

        let registry = server
            .mock("GET", "/v2/")
            .with_status(200)
            .expect_at_least(1)
            .create_async()
            .await;
        let oci_config = |registry: Url| OciRemoteCacheConfig {
            registry,
            repository: "acme/cache".into(),
            namespace: "acme".into(),
            token: Some("secret".into()),
            connect_timeout: TIMEOUT,
            read_timeout: TIMEOUT,
            download_timeout: TIMEOUT,
            retries: 0,
        };
        let oci = RemoteCacheClient::new_oci(oci_config(url.clone())).unwrap();
        let _ = oci.check_connection().await;
        registry.assert_async().await;

        // An HTTPS registry on this machine may name a plain-HTTP token
        // service on it, which gets the registry token.
        let realm = server
            .mock("GET", "/token")
            .with_status(200)
            .expect(1)
            .create_async()
            .await;
        let oci =
            OciRemoteCache::new(oci_config("https://localhost:5000".parse().unwrap())).unwrap();
        let realm_url = url.join("token").unwrap();
        let _ = oci.client_for(&realm_url).get(realm_url).send().await;
        realm.assert_async().await;
    }
}
