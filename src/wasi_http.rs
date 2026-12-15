// Copyright 2026 Seungjin Kim
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.

//! One HTTP request via `wasi:http@0.3.0` (WASI preview 3).
//!
//! `client.send` is async, request/response bodies are `stream<u8>`, and the
//! request body must be written concurrently with `send` (the body stream
//! backpressures until the sender drains it), so the writer runs in a spawned
//! task. Response bodies are read to completion before returning.

use anyhow::Result;
use wasip3::http::client;
use wasip3::http::types::{
    ErrorCode, Headers, Method, Request, Response, Scheme, Trailers,
};
use wasip3::wit_future;
use wasip3::wit_stream;

pub async fn http_request(
    method: Method,
    url: &str,
    headers: Vec<(String, Vec<u8>)>,
    body: Option<Vec<u8>>,
) -> Result<Vec<u8>> {
    http_request_recursive(method, url, headers, body, 0).await
}

#[async_recursion::async_recursion]
async fn http_request_recursive(
    method: Method,
    url: &str,
    headers: Vec<(String, Vec<u8>)>,
    body: Option<Vec<u8>>,
    redirect_count: u32,
) -> Result<Vec<u8>> {
    if redirect_count > 5 {
        return Err(anyhow::anyhow!("too many redirects"));
    }

    let parsed_url = url::Url::parse(url)?;
    let scheme = match parsed_url.scheme() {
        "http" => Scheme::Http,
        "https" => Scheme::Https,
        _ => Scheme::Other(parsed_url.scheme().to_string()),
    };

    let request_headers = Headers::new();
    let mut has_content_length = false;
    for (k, v) in &headers {
        if k.eq_ignore_ascii_case("content-length") {
            has_content_length = true;
        }
        request_headers
            .set(k, std::slice::from_ref(v))
            .map_err(|_| anyhow::anyhow!("failed to set header {}", k))?;
    }
    if !has_content_length && let Some(ref b) = body {
        request_headers
            .set("Content-Length", &[b.len().to_string().into_bytes()])
            .map_err(|_| {
                anyhow::anyhow!("failed to set Content-Length header")
            })?;
    }

    let path = parsed_url.path();
    let query = parsed_url.query();
    let path_with_query = if let Some(q) = query {
        format!("{}?{}", path, q)
    } else {
        path.to_string()
    };

    let host = parsed_url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("missing host in URL: {}", url))?;
    let authority = match parsed_url.port() {
        Some(p) => format!("{}:{}", host, p),
        None => host.to_string(),
    };

    // Body stream + trailers future. The request takes ownership of the
    // reader; the writer is drained by `client::send` concurrently.
    let (mut writer, reader) = wit_stream::new::<u8>();
    let (_trailers_tx, trailers_rx) =
        wit_future::new::<Result<Option<Trailers>, ErrorCode>>(|| Ok(None));

    let (request, _sent) = Request::new(
        request_headers,
        body.as_ref().map(|_| reader),
        trailers_rx,
        None,
    );
    request
        .set_method(&method)
        .map_err(|_| anyhow::anyhow!("failed to set method"))?;
    request
        .set_scheme(Some(&scheme))
        .map_err(|_| anyhow::anyhow!("failed to set scheme"))?;
    request
        .set_authority(Some(&authority))
        .map_err(|_| anyhow::anyhow!("failed to set authority"))?;
    request
        .set_path_with_query(Some(&path_with_query))
        .map_err(|_| anyhow::anyhow!("failed to set path"))?;

    if let Some(ref b) = body {
        let b = b.clone();
        wasip3::spawn_local(async move {
            let _ = writer.write_all(b).await;
            drop(writer);
        });
    } else {
        drop(writer);
    }

    // `client::send` is async in p3 and has no per-request timeout options.
    // (A `select`-based deadline is deliberately NOT used: cancelling `send`
    // mid-flight leaves the wasmtime host socket unusable for later requests.)
    let response = client::send(request)
        .await
        .map_err(|e| anyhow::anyhow!("HTTP transport error: {:?}", e))?;

    let status = response.get_status_code();

    // Read the Location header before the body consumes the response.
    let location = response
        .get_headers()
        .get("location")
        .into_iter()
        .next()
        .map(|values| values.into_iter().collect::<Vec<u8>>())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let resp_body = read_body(response).await?;

    if matches!(status, 301 | 302 | 303 | 307 | 308)
        && let Some(location) = location
    {
        // Resolve relative URLs.
        let absolute_location = if location.starts_with("http") {
            location
        } else {
            parsed_url.join(&location)?.to_string()
        };

        // For 303, always change method to GET. For 301/302, most clients
        // do too.
        let is_get = matches!(method, Method::Get);
        let next_method =
            if status == 303 || (matches!(status, 301 | 302) && !is_get) {
                Method::Get
            } else {
                method.clone()
            };

        // When the method changes to GET, the request body and its
        // Content-* headers must be dropped.
        let (headers, body) = if !is_get && matches!(next_method, Method::Get) {
            let headers = headers
                .into_iter()
                .filter(|(k, _)| {
                    !k.eq_ignore_ascii_case("content-length")
                        && !k.eq_ignore_ascii_case("content-type")
                })
                .collect();
            (headers, None)
        } else {
            (headers, body)
        };

        return http_request_recursive(
            next_method,
            &absolute_location,
            headers,
            body,
            redirect_count + 1,
        )
        .await;
    }

    if !(200..300).contains(&status) {
        let error_body = String::from_utf8_lossy(&resp_body);

        eprintln!("\n=== HTTP REQUEST FAILED ===");
        eprintln!("Method: {:?}", method);
        eprintln!("URL: {}", url);
        eprintln!("Status Code: {}", status);
        eprintln!("Response Body: {}", error_body);
        eprintln!("===========================\n");

        return Err(anyhow::anyhow!(
            "HTTP request to {} failed with status {}: {}",
            url,
            status,
            error_body
        ));
    }

    Ok(resp_body)
}

async fn read_body(response: Response) -> Result<Vec<u8>> {
    let (_res_tx, res_rx) = wit_future::new::<Result<(), ErrorCode>>(|| Ok(()));
    let (reader, _trailers) = Response::consume_body(response, res_rx);
    Ok(reader.collect().await)
}
