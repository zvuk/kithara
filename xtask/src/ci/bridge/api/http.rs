use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{
    Method, Url,
    blocking::{Client, RequestBuilder, Response},
};
use serde_json::Value;

pub(super) enum Payload<'a> {
    Json(&'a Value),
    Form(&'a [(String, String)]),
}

pub(super) struct Api {
    client: Client,
}

impl Api {
    pub(super) fn new() -> Result<Self> {
        let builder = Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent("kithara-git-bridge/1")
            .redirect(reqwest::redirect::Policy::none());
        Ok(Self {
            client: builder.build().context("building bridge HTTP client")?,
        })
    }

    pub(super) fn request(
        &self,
        method: &Method,
        url: &Url,
        authorization: (&str, &str),
        payload: Option<&Payload<'_>>,
    ) -> Result<Value> {
        response_json(
            self.build_request(method, url, authorization, payload),
            method,
            url,
        )
    }

    pub(super) fn request_optional(
        &self,
        method: &Method,
        url: &Url,
        authorization: (&str, &str),
        payload: Option<&Payload<'_>>,
    ) -> Result<Option<Value>> {
        send_optional_json(
            self.build_request(method, url, authorization, payload),
            method,
            url,
            true,
        )
    }

    pub(super) fn gitlab_page(
        &self,
        url: &Url,
        token: &str,
    ) -> Result<(Value, Option<String>)> {
        let response = self
            .build_request(&Method::GET, url, ("PRIVATE-TOKEN", token), None)
            .send()
            .with_context(|| format!("GET {url} failed"))?;
        let next = response
            .headers()
            .get("x-next-page")
            .map(|value| value.to_str().map(str::to_owned))
            .transpose()?;
        let page = read_json(response, &Method::GET, url, false)?.context("missing page")?;
        Ok((page, next))
    }

    pub(super) fn artifact(&self, url: &Url, token: &str) -> Result<String> {
        let response = self.build_request(&Method::GET, url, ("PRIVATE-TOKEN", token), None)
            .send()?.error_for_status()?;
        if !response.status().is_success() {
            bail!("missing job artifact");
        }
        Ok(String::from_utf8(response.bytes()?.to_vec())?)
    }

    fn build_request(
        &self,
        method: &Method,
        url: &Url,
        authorization: (&str, &str),
        payload: Option<&Payload<'_>>,
    ) -> RequestBuilder {
        let request = self
            .client
            .request(method.clone(), url.clone())
            .header(authorization.0, authorization.1);
        match payload {
            Some(Payload::Json(body)) => request.json(body),
            Some(Payload::Form(form)) => request.form(form),
            None => request,
        }
    }
}

fn response_json(request: RequestBuilder, method: &Method, url: &Url) -> Result<Value> {
    send_optional_json(request, method, url, false)?.context("missing response value")
}

fn send_optional_json(
    request: RequestBuilder,
    method: &Method,
    url: &Url,
    allow_not_found: bool,
) -> Result<Option<Value>> {
    let response = request
        .send()
        .with_context(|| format!("{method} {url} failed"))?;
    read_json(response, method, url, allow_not_found)
}

fn read_json(
    response: Response,
    method: &Method,
    url: &Url,
    allow_not_found: bool,
) -> Result<Option<Value>> {
    let status = response.status();
    let request_id = response.headers().get("x-github-request-id").cloned();
    let server = response.headers().get("server").cloned();
    let date = response.headers().get("date").cloned();
    if allow_not_found && status == reqwest::StatusCode::NOT_FOUND {
        let body = response
            .text()
            .with_context(|| format!("reading {method} {url} 404 response"))?;
        if serde_json::from_str::<Value>(&body)
            .ok()
            .is_some_and(|value| value.is_object())
        {
            return Ok(None);
        }
        bail!(
            "{method} {url} failed with HTTP {status} (non-JSON 404; request_id={request_id:?}, \
             server={server:?}, date={date:?})"
        );
    }
    if !status.is_success() {
        bail!(
            "{method} {url} failed with HTTP {status} (request_id={request_id:?}, server={server:?}, \
             date={date:?})"
        );
    }
    let body = response
        .text()
        .with_context(|| format!("reading {method} {url} response"))?;
    if body.trim().is_empty() {
        Ok(Some(Value::Null))
    } else {
        serde_json::from_str(&body)
            .map(Some)
            .with_context(|| format!("parsing {method} {url} response"))
    }
}

pub(in crate::ci) fn paginated(
    mut fetch: impl FnMut(usize) -> Result<Value>,
    field: Option<&str>,
) -> Result<Vec<Value>> {
    const PAGE_SIZE: usize = 100;
    let mut result = Vec::new();
    let mut page = 1;
    let mut total = None;
    loop {
        let response = fetch(page)?;
        match (total, response.get("total_count")) {
            (expected, Some(count)) => {
                let count = count
                    .as_u64()
                    .context("API total_count was not a nonnegative integer")?;
                if expected.is_some_and(|expected| expected != count) {
                    bail!("API total_count changed while reading pages");
                }
                total = Some(count);
            }
            (Some(_), None) => bail!("API page omitted its previous total_count"),
            (None, None) => {}
        }
        let values = field.map_or(&response, |field| &response[field]);
        let values = values.as_array().context("API page was not an array")?;
        result.extend(values.iter().cloned());
        if values.len() < PAGE_SIZE {
            if total.is_some_and(|total| total != result.len() as u64) {
                bail!("API pages did not contain their declared total_count");
            }
            return Ok(result);
        }
        page += 1;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn http_failure_keeps_headers_when_the_body_is_incomplete() {
        use std::io::{BufRead as _, Write as _};

        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/jobs", server.local_addr().unwrap())).unwrap();
        let responder = std::thread::spawn(move || {
            let (stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = std::io::BufReader::new(stream);
            let mut line = String::new();
            while request.read_line(&mut line).unwrap() > 0 {
                if line == "\r\n" {
                    break;
                }
                line.clear();
            }
            request
                .get_mut()
                .write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 1024\r\nX-GitHub-Request-Id: incomplete-body\r\nServer: test-gateway\r\nDate: Thu, 05 Nov 2026 13:21:54 GMT\r\nConnection: close\r\n\r\nshort",
                )
                .unwrap();
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let error = response_json(client.get(url.clone()), &Method::GET, &url)
            .unwrap_err()
            .to_string();
        responder.join().unwrap();
        for expected in [
            "HTTP 502",
            "incomplete-body",
            "test-gateway",
            "Thu, 05 Nov 2026 13:21:54 GMT",
        ] {
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn http_failure_retains_origin_headers_without_dumping_credentials() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/jobs", server.server_addr())).unwrap();
        let responder = std::thread::spawn(move || {
            let request = server
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            let mut response =
                tiny_http::Response::from_string("{\"message\":\"private-error-body\"}")
                    .with_status_code(502);
            for (name, value) in [
                ("X-GitHub-Request-Id", "test-request-id"),
                ("Server", "test-gateway"),
                ("Date", "Thu, 05 Nov 2026 13:21:54 GMT"),
                ("Set-Cookie", "private-response-cookie"),
                ("Authorization", "private-response-token"),
            ] {
                response.add_header(tiny_http::Header::from_bytes(name, value).unwrap());
            }
            request.respond(response).unwrap();
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let error = response_json(
            client.get(url.clone()).bearer_auth("private-request-token"),
            &Method::GET,
            &url,
        )
        .unwrap_err()
        .to_string();
        responder.join().unwrap();
        for expected in [
            "HTTP 502",
            "test-request-id",
            "test-gateway",
            "Thu, 05 Nov 2026 13:21:54 GMT",
        ] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(!error.contains("private-"), "{error}");
    }

    #[test]
    fn all_pages_are_collected_for_jobs_bridges_runs_and_commit_statuses() {
        for field in [
            None,
            Some("jobs"),
            Some("workflow_runs"),
            Some("statuses"),
            Some("check_runs"),
        ] {
            let mut requested = Vec::new();
            let values = paginated(
                |page| {
                    requested.push(page);
                    let count = if page < 3 { 100 } else { 1 };
                    let entries = (0..count)
                        .map(|index| json!({"id": (page - 1) * 100 + index}))
                        .collect::<Vec<_>>();
                    Ok(field.map_or_else(
                        || json!(entries),
                        |field| json!({(field): entries, "total_count": 201}),
                    ))
                },
                field,
            )
            .unwrap();
            assert_eq!(requested, [1, 2, 3]);
            assert_eq!(values.len(), 201);
            assert_eq!(values[200]["id"], 200);
        }
    }

    #[test]
    fn a_later_page_error_is_not_an_incomplete_success() {
        let result = paginated(
            |page| {
                if page == 1 {
                    Ok(json!(vec![Value::Null; 100]))
                } else {
                    bail!("second page unavailable")
                }
            },
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn declared_counts_reject_truncation_and_inconsistent_pages() {
        for second in [
            json!({"check_runs": [], "total_count": 101}),
            json!({"check_runs": [{"id": 100}], "total_count": 102}),
            json!({"check_runs": [{"id": 100}]}),
        ] {
            let result = paginated(
                |page| {
                    Ok(if page == 1 {
                        json!({"check_runs": vec![Value::Null; 100], "total_count": 101})
                    } else {
                        second.clone()
                    })
                },
                Some("check_runs"),
            );
            assert!(result.is_err());
        }
        for invalid in [json!(-1), json!("100"), Value::Null] {
            assert!(
                paginated(
                    |_| Ok(json!({"check_runs": [], "total_count": invalid})),
                    Some("check_runs")
                )
                .is_err()
            );
        }
    }

    #[test]
    fn optional_request_handles_json_not_found_and_preserves_errors() {
        for (status_code, body, expect_none) in [
            (404, "{\"message\":\"404 Variable Not Found\"}", true),
            (404, "<html>404 Not Found</html>", false),
            (403, "{\"message\":\"denied\"}", false),
            (502, "{\"message\":\"bad gateway\"}", false),
        ] {
            let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
            let url = Url::parse(&format!(
                "http://{}/variables/TRUSTED_AUTHOR_LIST",
                server.server_addr()
            ))
            .unwrap();
            let responder = std::thread::spawn(move || {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                let response = tiny_http::Response::from_string(body).with_status_code(status_code);
                request.respond(response).unwrap();
            });
            let client = Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap();
            let result = send_optional_json(client.get(url.clone()), &Method::GET, &url, true);
            responder.join().unwrap();
            if expect_none {
                assert_eq!(result.unwrap(), None, "status={status_code}");
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(&format!("HTTP {status_code}")), "{error}");
            }
        }
    }
}
