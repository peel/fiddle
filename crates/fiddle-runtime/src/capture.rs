use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use rig_core::http_client::{
    self, HeaderMap, HttpClientExt, LazyBody, MultipartForm, Request, Response, StreamingResponse,
};
use rig_core::wasm_compat::WasmCompatSend;
use serde_json::{json, Value};

use crate::gateway::Redaction;

pub struct Capture {
    dir: PathBuf,
    redaction: Redaction,
    label: Mutex<String>,
    next: AtomicU64,
}

impl Capture {
    pub fn new(dir: &Path, credential: &str) -> std::io::Result<Arc<Capture>> {
        std::fs::create_dir_all(dir)?;
        Ok(Arc::new(Capture {
            dir: dir.to_path_buf(),
            redaction: Redaction::of(credential),
            label: Mutex::new("unlabelled".to_string()),
            next: AtomicU64::new(0),
        }))
    }

    pub fn label(&self, label: &str) {
        *self
            .label
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = label.to_string();
        self.next.store(0, Ordering::SeqCst);
    }

    fn begin(&self) -> String {
        let label = self
            .label
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        format!("{label}-{:03}", self.next.fetch_add(1, Ordering::SeqCst))
    }

    fn write(&self, name: &str, side: &str, value: Value) {
        let text = serde_json::to_string_pretty(&value).unwrap_or_default();
        let text = match self.redaction.redacted(&text, usize::MAX) {
            Some(redacted) => redacted.text,
            None => text,
        };
        let _ = std::fs::write(self.dir.join(format!("{name}-{side}.json")), text);
    }
}

const REPORTED_COST: &str = "x-litellm-response-cost";

#[derive(Clone, Default)]
pub struct Costs(Arc<Mutex<Vec<Option<u64>>>>);

impl Costs {
    fn push(&self, cost: Option<u64>) {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(cost);
    }

    pub fn total(&self) -> u64 {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .flatten()
            .fold(0u64, |total, micros| total.saturating_add(*micros))
    }

    pub fn drain(&self) -> Vec<Option<u64>> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }
}

pub fn usd_micros(text: &str) -> Option<u64> {
    let text = text.trim();
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(at) => (&text[..at], text[at + 1..].parse::<i32>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let plain = |part: &str| part.chars().all(|c| c.is_ascii_digit());
    if whole.len() + fraction.len() == 0 || !plain(whole) || !plain(fraction) {
        return None;
    }
    let digits = format!("{whole}{fraction}");
    if digits.len() > 30 {
        return None;
    }
    let value: u128 = digits.parse().ok()?;
    let scale = exponent
        .checked_sub(i32::try_from(fraction.len()).ok()?)?
        .checked_add(6)?;
    let micros = match scale {
        scale if scale >= 0 => value.checked_mul(10u128.checked_pow(scale.unsigned_abs())?)?,
        scale if scale.unsigned_abs() > 38 => u128::from(value > 0),
        scale => value.div_ceil(10u128.pow(scale.unsigned_abs())),
    };
    u64::try_from(micros).ok()
}

fn kept(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    !["auth", "cookie", "api-key", "token", "secret"]
        .iter()
        .any(|word| name.contains(word))
}

fn headers(map: &HeaderMap) -> Value {
    Value::Object(
        map.iter()
            .filter(|(name, _)| kept(name.as_str()))
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    Value::String(value.to_str().unwrap_or("<not text>").to_string()),
                )
            })
            .collect(),
    )
}

#[derive(Clone, Default)]
pub struct Capturing {
    inner: reqwest::Client,
    capture: Option<Arc<Capture>>,
    costs: Costs,
}

impl Capturing {
    pub fn new(capture: Option<Arc<Capture>>) -> Capturing {
        Capturing {
            inner: reqwest::Client::new(),
            capture,
            costs: Costs::default(),
        }
    }

    pub fn costs(&self) -> Costs {
        self.costs.clone()
    }
}

impl HttpClientExt for Capturing {
    fn send<T, U>(
        &self,
        req: Request<T>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody<U>>>> + WasmCompatSend + 'static
    where
        T: Into<Bytes>,
        T: WasmCompatSend,
        U: From<Bytes>,
        U: WasmCompatSend + 'static,
    {
        let (parts, body) = req.into_parts();
        let body: Bytes = body.into();
        let named = self.capture.as_ref().map(|capture| {
            let name = capture.begin();
            capture.write(
                &name,
                "request",
                json!({
                    "method": parts.method.as_str(),
                    "path": parts.uri.path(),
                    "headers": headers(&parts.headers),
                    "body": String::from_utf8_lossy(&body),
                }),
            );
            (Arc::clone(capture), name)
        });
        let request = Request::from_parts(parts, body);
        let inner = self.inner.clone();
        let costs = self.costs.clone();
        async move {
            match inner.send::<Bytes, Bytes>(request).await {
                Ok(response) => {
                    let (parts, lazy) = response.into_parts();
                    costs.push(
                        parts
                            .headers
                            .get(REPORTED_COST)
                            .and_then(|value| value.to_str().ok())
                            .and_then(usd_micros),
                    );
                    let bytes = lazy.await?;
                    if let Some((capture, name)) = &named {
                        capture.write(
                            name,
                            "response",
                            json!({
                                "status": parts.status.as_u16(),
                                "headers": headers(&parts.headers),
                                "body": String::from_utf8_lossy(&bytes),
                            }),
                        );
                    }
                    let body: LazyBody<U> = Box::pin(async move { Ok(U::from(bytes)) });
                    Ok(Response::from_parts(parts, body))
                }
                Err(error) => {
                    costs.push(None);
                    if let Some((capture, name)) = &named {
                        let value = match &error {
                            http_client::Error::InvalidStatusCodeWithMessage(status, message) => {
                                json!({"status": status.as_u16(), "body": message})
                            }
                            http_client::Error::InvalidStatusCode(status) => {
                                json!({"status": status.as_u16()})
                            }
                            other => json!({"error": other.to_string()}),
                        };
                        capture.write(name, "response", value);
                    }
                    Err(error)
                }
            }
        }
    }

    fn send_multipart<U>(
        &self,
        req: Request<MultipartForm>,
    ) -> impl Future<Output = http_client::Result<Response<LazyBody<U>>>> + WasmCompatSend + 'static
    where
        U: From<Bytes>,
        U: WasmCompatSend + 'static,
    {
        self.inner.send_multipart(req)
    }

    fn send_streaming<T>(
        &self,
        req: Request<T>,
    ) -> impl Future<Output = http_client::Result<StreamingResponse>> + WasmCompatSend
    where
        T: Into<Bytes> + WasmCompatSend,
    {
        self.inner.send_streaming(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reported_cost_in_usd_rounds_up_to_whole_micros() {
        assert_eq!(usd_micros("0.000123"), Some(123));
        assert_eq!(usd_micros("0.0001231"), Some(124));
        assert_eq!(usd_micros("1.5e-05"), Some(15));
        assert_eq!(usd_micros("1.51E-05"), Some(16));
        assert_eq!(usd_micros("2"), Some(2_000_000));
        assert_eq!(usd_micros("0"), Some(0));
        assert_eq!(usd_micros("0.0000001"), Some(1));
        assert_eq!(usd_micros("-0.1"), None);
        assert_eq!(usd_micros("free"), None);
        assert_eq!(usd_micros(""), None);
    }
}
