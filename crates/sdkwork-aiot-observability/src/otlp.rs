use std::fmt;
use std::io::Read;
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{RuntimeMetricFields, TraceFields};

const DEFAULT_OTLP_TIMEOUT_MS: u64 = 500;
const DEFAULT_OTLP_CONNECT_TIMEOUT_MS: u64 = 1_000;
const DEFAULT_OTLP_MAX_RESPONSE_BYTES: u64 = 64 * 1024;
const DEFAULT_OTLP_EXPORT_QUEUE_CAPACITY: usize = 1_024;
const MAX_OTLP_EXPORT_QUEUE_CAPACITY: usize = 1_024;
const MAX_OTLP_EXPORT_PAYLOAD_BYTES: usize = 64 * 1024;
const DEFAULT_OTLP_SERVICE_NAME: &str = "sdkwork-aiot";

type OtlpExportJob = (OtlpEndpoint, String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtlpEndpoint {
    pub host: String,
    pub port: u16,
    pub path: String,
    scheme: String,
}

#[derive(Debug)]
enum OtlpExportError {
    Http { status: u16, body: String },
    Transport(String),
    ResponseTooLarge { limit: u64 },
    ResponseBody(String),
}

impl fmt::Display for OtlpExportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { status, body } => {
                write!(formatter, "otlp_http_error status={status} body={body}")
            }
            Self::Transport(error) => write!(formatter, "otlp_transport_error error={error}"),
            Self::ResponseTooLarge { limit } => {
                write!(formatter, "otlp_response_too_large limit_bytes={limit}")
            }
            Self::ResponseBody(error) => {
                write!(formatter, "otlp_response_body_error error={error}")
            }
        }
    }
}

impl std::error::Error for OtlpExportError {}

pub fn configured_otlp_endpoint() -> Option<OtlpEndpoint> {
    let raw = std::env::var("SDKWORK_AIOT_OTLP_ENDPOINT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())?;
    parse_otlp_endpoint(&raw)
}

pub fn otlp_export_enabled() -> bool {
    configured_otlp_endpoint().is_some()
}

pub fn configured_otlp_service_name() -> String {
    std::env::var("SDKWORK_AIOT_OTLP_SERVICE_NAME")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_OTLP_SERVICE_NAME.to_string())
}

pub fn export_trace_event(event: &str, fields: &TraceFields) {
    let Some(endpoint) = configured_otlp_endpoint() else {
        return;
    };
    let payload = format_otlp_trace_payload(event, fields, &configured_otlp_service_name());
    dispatch_otlp_export(endpoint, payload);
}

pub fn export_runtime_metric(fields: &RuntimeMetricFields) {
    let Some(endpoint) = configured_otlp_endpoint() else {
        return;
    };
    let payload = format_otlp_runtime_metric_payload(fields, &configured_otlp_service_name());
    dispatch_otlp_export(endpoint, payload);
}

pub fn export_api_request_trace(method: &str, path: &str, status: u16) {
    let Some(endpoint) = configured_otlp_endpoint() else {
        return;
    };
    let trace_id = otlp_hex_id(&format!("api:{method}:{path}"), 16);
    let fields = TraceFields::new(trace_id).session(format!("{method} {path}"));
    let mut payload =
        format_otlp_trace_payload("api.request", &fields, &configured_otlp_service_name());
    payload = inject_span_attributes(
        &payload,
        &[
            ("http.method", method),
            ("http.route", path),
            ("http.status_code", &status.to_string()),
        ],
    );
    dispatch_otlp_export(endpoint, payload);
}

pub fn format_otlp_trace_payload(event: &str, fields: &TraceFields, service_name: &str) -> String {
    let trace_id = otlp_hex_id(&fields.trace_id, 16);
    let span_id = otlp_hex_id(&format!("{event}:{}", fields.trace_id), 8);
    let now_nano = unix_time_nanos();
    let mut attributes = vec![
        otlp_string_attribute("event.name", event),
        otlp_string_attribute("trace.source_id", &fields.trace_id),
    ];
    append_optional_string_attribute(&mut attributes, "tenant.id", fields.tenant_id.as_deref());
    append_optional_string_attribute(
        &mut attributes,
        "organization.id",
        fields.organization_id.as_deref(),
    );
    append_optional_string_attribute(&mut attributes, "product.id", fields.product_id.as_deref());
    append_optional_string_attribute(&mut attributes, "device.id", fields.device_id.as_deref());
    append_optional_string_attribute(&mut attributes, "session.id", fields.session_id.as_deref());
    append_optional_string_attribute(
        &mut attributes,
        "connection.id",
        fields.connection_id.as_deref(),
    );
    append_optional_string_attribute(&mut attributes, "adapter.id", fields.adapter_id.as_deref());
    append_optional_string_attribute(
        &mut attributes,
        "protocol.id",
        fields.protocol_id.as_deref(),
    );
    append_optional_string_attribute(
        &mut attributes,
        "message.class",
        fields.message_class.as_deref(),
    );
    append_optional_string_attribute(
        &mut attributes,
        "semantic.type",
        fields.semantic_type.as_deref(),
    );
    append_optional_string_attribute(&mut attributes, "command.id", fields.command_id.as_deref());

    format_otlp_span_payload(
        service_name,
        &trace_id,
        &span_id,
        event,
        now_nano,
        now_nano,
        &attributes,
    )
}

pub fn format_otlp_runtime_metric_payload(
    fields: &RuntimeMetricFields,
    service_name: &str,
) -> String {
    let trace_id = otlp_hex_id(
        &format!(
            "metric:{}:{}",
            fields.component,
            fields.node_id.as_deref().unwrap_or("local")
        ),
        16,
    );
    let span_id = otlp_hex_id(&format!("runtime.metric:{}", fields.component), 8);
    let now_nano = unix_time_nanos();
    let mut attributes = vec![
        otlp_string_attribute("event.name", "runtime.metric"),
        otlp_string_attribute("component", &fields.component),
    ];
    append_optional_string_attribute(&mut attributes, "tenant.id", fields.tenant_id.as_deref());
    append_optional_string_attribute(
        &mut attributes,
        "protocol.id",
        fields.protocol_id.as_deref(),
    );
    append_optional_string_attribute(&mut attributes, "node.id", fields.node_id.as_deref());
    append_optional_u64_attribute(&mut attributes, "node.connections", fields.node_connections);
    append_optional_u64_attribute(&mut attributes, "tenant.sessions", fields.tenant_sessions);
    append_optional_u64_attribute(&mut attributes, "device.inflight", fields.device_inflight);
    append_optional_u64_attribute(&mut attributes, "outbox.lag", fields.outbox_lag);
    append_optional_string_attribute(
        &mut attributes,
        "backpressure.action",
        fields.backpressure_action.as_deref(),
    );

    format_otlp_span_payload(
        service_name,
        &trace_id,
        &span_id,
        "runtime.metric",
        now_nano,
        now_nano,
        &attributes,
    )
}

pub fn parse_otlp_endpoint(raw: &str) -> Option<OtlpEndpoint> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() {
        return None;
    }
    let host = url.host_str()?.to_string();
    let default_port = if url.scheme() == "https" { 443 } else { 4318 };
    let port = url.port().unwrap_or(default_port);
    let path = if url.path().is_empty() || url.path() == "/" {
        "/v1/traces".to_string()
    } else {
        url.path().to_string()
    };
    Some(OtlpEndpoint {
        host,
        port,
        path,
        scheme: url.scheme().to_string(),
    })
}

impl OtlpEndpoint {
    fn url(&self) -> String {
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("{}://{host}:{}{}", self.scheme, self.port, self.path)
    }
}

fn dispatch_otlp_export(endpoint: OtlpEndpoint, payload: String) {
    let Some(sender) = export_sender() else {
        return;
    };
    enqueue_otlp_export(sender, (endpoint, payload));
}

fn enqueue_otlp_export(sender: &mpsc::SyncSender<OtlpExportJob>, job: OtlpExportJob) -> bool {
    if job.1.len() > MAX_OTLP_EXPORT_PAYLOAD_BYTES {
        eprintln!("sdkwork-aiot-observability otlp_export_payload_too_large");
        return false;
    }
    match sender.try_send(job) {
        Ok(()) => true,
        Err(mpsc::TrySendError::Full(_)) => {
            eprintln!("sdkwork-aiot-observability otlp_export_queue_overflow");
            false
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            eprintln!("sdkwork-aiot-observability otlp_export_worker_disconnected");
            false
        }
    }
}

fn export_sender() -> Option<&'static mpsc::SyncSender<OtlpExportJob>> {
    static EXPORTER: OnceLock<Option<mpsc::SyncSender<OtlpExportJob>>> = OnceLock::new();
    EXPORTER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel(otlp_export_queue_capacity());
            let spawned = std::thread::Builder::new()
                .name("sdkwork-aiot-otlp-export".to_string())
                .spawn(move || run_otlp_export_worker(receiver));
            if spawned.is_err() {
                eprintln!("sdkwork-aiot-observability otlp_export_worker_spawn_failed");
                return None;
            }
            Some(sender)
        })
        .as_ref()
}

fn run_otlp_export_worker(receiver: mpsc::Receiver<OtlpExportJob>) {
    while let Ok((endpoint, payload)) = receiver.recv() {
        if let Err(error) = post_otlp_json(&endpoint, &payload) {
            eprintln!("sdkwork-aiot-observability otlp_export_failed error={error}");
        }
    }
}

fn post_otlp_json(endpoint: &OtlpEndpoint, payload: &str) -> Result<(), OtlpExportError> {
    post_otlp_json_with_limit(endpoint, payload, otlp_max_response_bytes())
}

fn post_otlp_json_with_limit(
    endpoint: &OtlpEndpoint,
    payload: &str,
    max_response_bytes: u64,
) -> Result<(), OtlpExportError> {
    post_otlp_json_with_policy(
        endpoint,
        payload,
        max_response_bytes,
        Duration::from_millis(otlp_timeout_ms()),
        Duration::from_millis(otlp_connect_timeout_ms()),
    )
}

fn post_otlp_json_with_policy(
    endpoint: &OtlpEndpoint,
    payload: &str,
    max_response_bytes: u64,
    request_timeout: Duration,
    connect_timeout: Duration,
) -> Result<(), OtlpExportError> {
    let agent = ureq::AgentBuilder::new()
        .timeout(request_timeout)
        .timeout_connect(connect_timeout)
        .build();
    let response = agent
        .post(&endpoint.url())
        .set("Content-Type", "application/json")
        .send_string(payload)
        .map_err(|error| match error {
            ureq::Error::Status(status, response) => {
                let limit = max_response_bytes.min(8 * 1024);
                let mut body = Vec::new();
                let read_result = response
                    .into_reader()
                    .take(limit + 1)
                    .read_to_end(&mut body);
                let body = match read_result {
                    Ok(_) if body.len() as u64 <= limit => {
                        String::from_utf8_lossy(&body).into_owned()
                    }
                    Ok(_) => format!("<body truncated at {limit} bytes>"),
                    Err(error) => format!("<body read failed: {error}>"),
                };
                OtlpExportError::Http { status, body }
            }
            ureq::Error::Transport(error) => OtlpExportError::Transport(error.to_string()),
        })?;

    let mut body = Vec::new();
    response
        .into_reader()
        .take(max_response_bytes.saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|error| OtlpExportError::ResponseBody(error.to_string()))?;
    if body.len() as u64 > max_response_bytes {
        return Err(OtlpExportError::ResponseTooLarge {
            limit: max_response_bytes,
        });
    }
    Ok(())
}

fn format_otlp_span_payload(
    service_name: &str,
    trace_id: &str,
    span_id: &str,
    name: &str,
    start_nano: u128,
    end_nano: u128,
    attributes: &[String],
) -> String {
    let attributes_json = attributes.join(",");
    format!(
        r#"{{"resourceSpans":[{{"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"{service_name}"}}}}]}},"scopeSpans":[{{"spans":[{{"traceId":"{trace_id}","spanId":"{span_id}","name":"{name}","kind":1,"startTimeUnixNano":"{start_nano}","endTimeUnixNano":"{end_nano}","attributes":[{attributes_json}]}}]}}]}}]}}"#
    )
}

fn inject_span_attributes(payload: &str, pairs: &[(&str, &str)]) -> String {
    let extra = pairs
        .iter()
        .map(|(key, value)| otlp_string_attribute(key, value))
        .collect::<Vec<_>>()
        .join(",");
    payload.replacen("\"attributes\":[", &format!("\"attributes\":[{extra},"), 1)
}

fn otlp_string_attribute(key: &str, value: &str) -> String {
    format!(
        r#"{{"key":"{}","value":{{"stringValue":"{}"}}}}"#,
        json_escape(key),
        json_escape(value)
    )
}

fn append_optional_string_attribute(attributes: &mut Vec<String>, key: &str, value: Option<&str>) {
    if let Some(value) = value {
        attributes.push(otlp_string_attribute(key, value));
    }
}

fn append_optional_u64_attribute(attributes: &mut Vec<String>, key: &str, value: Option<u64>) {
    if let Some(value) = value {
        attributes.push(format!(
            r#"{{"key":"{}","value":{{"intValue":"{}"}}}}"#,
            json_escape(key),
            value
        ));
    }
}

fn otlp_hex_id(input: &str, byte_len: usize) -> String {
    let mut state1 = 0u64;
    let mut state2 = 0u64;
    for (index, byte) in input.bytes().enumerate() {
        if index % 2 == 0 {
            state1 = state1.wrapping_mul(31).wrapping_add(u64::from(byte));
        } else {
            state2 = state2.wrapping_mul(37).wrapping_add(u64::from(byte));
        }
    }
    let mut out = format!("{state1:016x}{state2:016x}");
    out.truncate(byte_len * 2);
    if out.len() < byte_len * 2 {
        out.push_str(&"0".repeat(byte_len * 2 - out.len()));
    }
    out
}

fn unix_time_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0)
}

fn otlp_timeout_ms() -> u64 {
    std::env::var("SDKWORK_AIOT_OTLP_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_OTLP_TIMEOUT_MS)
        .max(1)
}

fn otlp_connect_timeout_ms() -> u64 {
    std::env::var("SDKWORK_AIOT_OTLP_CONNECT_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_OTLP_CONNECT_TIMEOUT_MS)
        .max(1)
}

fn otlp_max_response_bytes() -> u64 {
    std::env::var("SDKWORK_AIOT_OTLP_MAX_RESPONSE_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_OTLP_MAX_RESPONSE_BYTES)
        .max(1)
}

fn otlp_export_queue_capacity() -> usize {
    std::env::var("SDKWORK_AIOT_OTLP_EXPORT_QUEUE_CAPACITY")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_OTLP_EXPORT_QUEUE_CAPACITY)
        .clamp(1, MAX_OTLP_EXPORT_QUEUE_CAPACITY)
}

fn json_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    fn endpoint_with_response(
        status: &str,
        body: &str,
    ) -> (OtlpEndpoint, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            let expected_len = loop {
                let read = stream.read(&mut buffer).expect("request read");
                if read == 0 {
                    break request.len();
                }
                request.extend_from_slice(&buffer[..read]);
                if let Some(header_end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    let expected_len = header_end + 4 + content_length;
                    if request.len() >= expected_len {
                        break expected_len;
                    }
                }
            };
            assert!(request.len() >= expected_len);
            stream.write_all(response.as_bytes()).expect("response");
        });
        (
            parse_otlp_endpoint(&format!("http://{address}/v1/traces")).expect("endpoint"),
            handle,
        )
    }

    #[test]
    fn export_queue_rejects_overflow_without_blocking() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let endpoint = parse_otlp_endpoint("http://collector.example/v1/traces").expect("endpoint");
        assert!(enqueue_otlp_export(
            &sender,
            (endpoint.clone(), "first".to_string())
        ));
        assert!(!enqueue_otlp_export(
            &sender,
            (endpoint, "overflow".to_string())
        ));
        let (_, payload) = receiver.recv().expect("queued export");
        assert_eq!(payload, "first");
    }

    #[test]
    fn export_queue_rejects_oversized_payloads() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let endpoint = parse_otlp_endpoint("http://collector.example/v1/traces").expect("endpoint");
        assert!(!enqueue_otlp_export(
            &sender,
            (endpoint, "x".repeat(MAX_OTLP_EXPORT_PAYLOAD_BYTES + 1),)
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
    }

    #[test]
    fn https_endpoint_keeps_tls_scheme_and_default_port() {
        let endpoint =
            parse_otlp_endpoint("https://collector.example/v1/traces").expect("endpoint");
        assert_eq!(endpoint.scheme, "https");
        assert_eq!(endpoint.port, 443);
        assert_eq!(endpoint.url(), "https://collector.example:443/v1/traces");
    }

    #[test]
    fn http_failure_preserves_status_and_response_body() {
        let (endpoint, server) =
            endpoint_with_response("503 Service Unavailable", "collector down");
        let error = post_otlp_json_with_limit(&endpoint, "{}", 1024).expect_err("http error");
        assert!(matches!(
            error,
            OtlpExportError::Http { status: 503, ref body } if body == "collector down"
        ));
        server.join().expect("server");
    }

    #[test]
    fn successful_response_within_limit_is_accepted() {
        let (endpoint, server) = endpoint_with_response("200 OK", "ok");
        post_otlp_json_with_limit(&endpoint, "{}", 2).expect("successful export");
        server.join().expect("server");
    }

    #[test]
    fn successful_response_larger_than_limit_is_rejected() {
        let (endpoint, server) = endpoint_with_response("200 OK", "0123456789");
        let error = post_otlp_json_with_limit(&endpoint, "{}", 4).expect_err("bounded response");
        assert!(matches!(
            error,
            OtlpExportError::ResponseTooLarge { limit: 4 }
        ));
        server.join().expect("server");
    }

    #[test]
    fn slow_collector_exceeds_request_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            std::thread::sleep(Duration::from_millis(250));
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        let endpoint =
            parse_otlp_endpoint(&format!("http://{address}/v1/traces")).expect("endpoint");
        let error = post_otlp_json_with_policy(
            &endpoint,
            "{}",
            1024,
            Duration::from_millis(20),
            Duration::from_millis(20),
        )
        .expect_err("timeout");
        assert!(matches!(error, OtlpExportError::Transport(_)));
        server.join().expect("server");
    }

    #[test]
    fn connection_failure_is_classified_as_transport_error() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let endpoint =
            parse_otlp_endpoint(&format!("http://{address}/v1/traces")).expect("endpoint");
        let error = post_otlp_json_with_limit(&endpoint, "{}", 1024).expect_err("transport error");
        assert!(matches!(error, OtlpExportError::Transport(_)));
    }
}
