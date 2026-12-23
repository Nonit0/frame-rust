//! HTTPS requests for the online sources, with the proxy settings of the environment.

use std::io::Read;
use std::time::Duration;

/// Options of one request.
pub(crate) struct Get<'a> {
    pub host: &'a str,
    /// Path and query, already percent-encoded.
    pub path: &'a str,
    pub user_agent: &'a str,
    /// Fails once the body is larger than this.
    pub max_bytes: usize,
    pub allow_redirects: bool,
}

impl Get<'_> {
    /// Sends the request and hands the body to `on_chunk` together with its announced length
    /// (0 when unknown).
    pub(crate) fn stream(
        &self,
        on_chunk: impl FnMut(&[u8], u64) -> Result<(), String>,
    ) -> Result<(), String> {
        self.send(None, on_chunk)
    }

    /// Like [`stream`](Self::stream), but a POST with a URL-encoded form.
    pub(crate) fn post_form(
        &self,
        form: &str,
        on_chunk: impl FnMut(&[u8], u64) -> Result<(), String>,
    ) -> Result<(), String> {
        self.send(Some(form), on_chunk)
    }

    fn send(
        &self,
        form: Option<&str>,
        mut on_chunk: impl FnMut(&[u8], u64) -> Result<(), String>,
    ) -> Result<(), String> {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .https_only(true)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .max_redirects(if self.allow_redirects { 10 } else { 0 })
            .http_status_as_error(false)
            .build()
            .into();
        let host = self.host;
        let url = format!("https://{host}{}", self.path);
        let mut response = match form {
            None => agent
                .get(url)
                .header("User-Agent", self.user_agent)
                .header("Accept", "application/json, */*")
                .call(),
            Some(form) => agent
                .post(url)
                .header("User-Agent", self.user_agent)
                .header("Accept", "application/json, */*")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .send(form),
        }
        .map_err(|err| format!("HTTP request to {host} failed: {err}"))?;
        let status = response.status().as_u16();
        if status == 429 {
            return Err(format!(
                "{host} rate limit reached (HTTP 429). Please wait a few seconds and retry."
            ));
        }
        if !(200..300).contains(&status) {
            return Err(format!("{host} returned HTTP {status}"));
        }
        let total = response.body().content_length().unwrap_or(0);
        let mut reader = response.body_mut().as_reader();
        let mut buf = vec![0; 64 * 1024];
        let mut received = 0;
        loop {
            let read = reader
                .read(&mut buf)
                .map_err(|err| format!("reading from {host} failed: {err}"))?;
            if read == 0 {
                return Ok(());
            }
            received += read;
            if received > self.max_bytes {
                return Err(format!(
                    "Download exceeded safety limit ({} MB)",
                    self.max_bytes / (1024 * 1024)
                ));
            }
            on_chunk(&buf[..read], total)?;
        }
    }
}
