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
}

impl Capturing {
    pub fn new(capture: Option<Arc<Capture>>) -> Capturing {
        Capturing {
            inner: reqwest::Client::new(),
            capture,
        }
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
        async move {
            match inner.send::<Bytes, Bytes>(request).await {
                Ok(response) => {
                    let (parts, lazy) = response.into_parts();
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
