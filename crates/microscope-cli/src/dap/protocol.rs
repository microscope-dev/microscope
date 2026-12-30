use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(super) fn to_value(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceDto {
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presentation_hint: Option<&'static str>,
}

impl SourceDto {
    #[must_use]
    pub fn from_path(path: &std::path::Path) -> Self {
        Self {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            path: Some(path.display().to_string()),
            origin: None,
            presentation_hint: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PresentationHint {
    pub kind: &'static str,
    pub attributes: Vec<&'static str>,
}

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VariableMeta {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declaration_location_reference: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexed_variables: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub named_variables: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_location_reference: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub microscope_drawings: Option<Vec<String>>,
    pub variables_reference: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VariableDto {
    pub name: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evaluate_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presentation_hint: Option<PresentationHint>,
    #[serde(flatten)]
    pub meta: VariableMeta,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvaluateResponseDto {
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presentation_hint: Option<PresentationHint>,
    #[serde(flatten)]
    pub meta: VariableMeta,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetValueResponseDto {
    pub value: String,
    #[serde(flatten)]
    pub meta: VariableMeta,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadDto {
    pub id: i64,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StackFrameDto {
    pub id: i64,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceDto>,
    pub line: u64,
    pub column: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruction_pointer_reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presentation_hint: Option<&'static str>,
}

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeDto {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presentation_hint: Option<&'static str>,
    pub variables_reference: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub named_variables: Option<usize>,
    pub expensive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
}

impl ScopeDto {
    #[must_use]
    pub fn simple(name: impl Into<String>, variables_reference: i64, expensive: bool) -> Self {
        Self {
            name: name.into(),
            variables_reference,
            expensive,
            ..Self::default()
        }
    }
}

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    pub verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruction_reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BreakpointEventDto {
    pub reason: &'static str,
    pub breakpoint: BreakpointDto,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DataBreakpointInfoDto {
    pub data_id: Option<String>,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_types: Option<Vec<&'static str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_persist: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoppedEventDto {
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<i64>,
    pub preserve_focus_hint: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub all_threads_stopped: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hit_breakpoint_ids: Option<Vec<i64>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessEventDto {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_process_id: Option<u64>,
    pub is_local_process: bool,
    pub start_method: &'static str,
    pub pointer_size: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core_dump: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocationsResponseDto {
    pub source: SourceDto,
    pub line: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExceptionDetailsDto {
    pub message: String,
    pub type_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evaluate_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExceptionInfoResponseDto {
    pub exception_id: String,
    pub description: String,
    pub break_mode: &'static str,
    pub details: ExceptionDetailsDto,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionTargetDto {
    pub label: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub start: u64,
    pub length: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepInTargetDto {
    pub id: i64,
    pub label: String,
}

#[derive(Debug)]
pub enum Incoming {
    Request {
        seq: Value,
        command: String,
        arguments: Value,
    },

    Response {
        request_seq: Option<u64>,

        result: Result<Value, String>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum MessageError {
    #[error("the message is not valid JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("the message is not a JSON object")]
    NotAnObject,

    #[error("the message has no `type`")]
    MissingType,

    #[error("the request has no `command`")]
    MissingCommand,

    #[error("unsupported message type {0:?}")]
    UnsupportedType(String),
}

impl MessageError {
    pub fn request_seq(body: &[u8]) -> Option<(Value, String)> {
        let value = serde_json::from_slice::<Value>(body).ok()?;
        let seq = value.get("seq")?.clone();
        let command = value
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Some((seq, command))
    }
}

pub fn parse(body: &[u8]) -> Result<Incoming, MessageError> {
    let value = serde_json::from_slice::<Value>(body)?;
    let Value::Object(mut object) = value else {
        return Err(MessageError::NotAnObject);
    };

    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or(MessageError::MissingType)?
        .to_owned();
    match kind.as_str() {
        "request" => Ok(Incoming::Request {
            seq: object.remove("seq").unwrap_or(Value::Null),
            command: object
                .remove("command")
                .and_then(|command| command.as_str().map(str::to_owned))
                .ok_or(MessageError::MissingCommand)?,
            arguments: match object.remove("arguments") {
                None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
                Some(arguments) => arguments,
            },
        }),
        "response" => Ok(Incoming::Response {
            request_seq: object.get("request_seq").and_then(Value::as_u64),
            result: if object.get("success").and_then(Value::as_bool) == Some(true) {
                Ok(object.remove("body").unwrap_or(Value::Null))
            } else {
                Err(object
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("the client refused the request")
                    .to_owned())
            },
        }),
        other => Err(MessageError::UnsupportedType(other.to_owned())),
    }
}

#[derive(Debug)]
pub enum Outgoing {
    Response {
        request_seq: Value,
        command: String,
        result: Result<Value, ErrorBody>,

        binary: Option<Binary>,
    },
    Event {
        event: &'static str,
        body: Value,
    },

    Request {
        command: &'static str,
        arguments: Value,
        ticket: u64,
    },
}

/// Bulk bytes a response carries beside its JSON body. A DAP client reads
/// them as base64 in the body's `field`; `microscope web` sends them as a
/// binary WebSocket frame instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binary {
    pub field: &'static str,
    pub bytes: Vec<u8>,
}

impl Outgoing {
    pub fn to_json(&self, seq: u64) -> Value {
        let mut json = self.json(seq);
        if let Self::Response {
            result: Ok(_),
            binary: Some(binary),
            ..
        } = self
            && let Some(body) = json.get_mut("body").and_then(Value::as_object_mut)
        {
            body.insert(binary.field.into(), base64(&binary.bytes).into());
        }

        json
    }

    fn json(&self, seq: u64) -> Value {
        match self {
            Self::Response {
                request_seq,
                command,
                result: Ok(body),
                ..
            } => json!({
                "seq": seq,
                "type": "response",
                "request_seq": request_seq,
                "success": true,
                "command": command,
                "body": object_or_empty(body),
            }),
            Self::Response {
                request_seq,
                command,
                result: Err(error),
                ..
            } => json!({
                "seq": seq,
                "type": "response",
                "request_seq": request_seq,
                "success": false,
                "command": command,
                "message": error.short,
                "body": {"error": {
                    "id": 1,
                    "format": error.format,
                    "showUser": error.show_user,
                }},
            }),
            Self::Event { event, body } => json!({
                "seq": seq,
                "type": "event",
                "event": event,
                "body": object_or_empty(body),
            }),
            Self::Request {
                command, arguments, ..
            } => json!({
                "seq": seq,
                "type": "request",
                "command": command,
                "arguments": arguments,
            }),
        }
    }
}

fn object_or_empty(body: &Value) -> Value {
    if body.is_null() {
        json!({})
    } else {
        body.clone()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorBody {
    pub short: String,

    pub format: String,
    pub show_user: bool,
}

impl ErrorBody {
    pub fn new(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            short: message.clone(),
            format: escape_format(&message),
            show_user: false,
        }
    }

    pub fn shown(message: impl Into<String>) -> Self {
        Self {
            show_user: true,
            ..Self::new(message)
        }
    }

    #[must_use]
    pub fn not_stopped() -> Self {
        Self {
            short: "notStopped".to_owned(),
            ..Self::new("the program is running; this request needs it stopped")
        }
    }

    #[must_use]
    pub fn cancelled() -> Self {
        Self {
            short: "cancelled".to_owned(),
            ..Self::new("the request was cancelled")
        }
    }
}

fn escape_format(message: &str) -> String {
    message.replace('{', "{{").replace('}', "}}")
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InitializeArguments {
    pub lines_start_at1: Option<bool>,
    pub columns_start_at1: Option<bool>,
    pub supports_variable_type: Option<bool>,
    pub supports_run_in_terminal_request: Option<bool>,
    pub supports_start_debugging_request: Option<bool>,
    pub supports_memory_references: Option<bool>,
    pub supports_progress_reporting: Option<bool>,
    pub supports_invalidated_event: Option<bool>,
    pub supports_memory_event: Option<bool>,

    #[serde(rename = "supportsANSIStyling")]
    pub supports_ansi_styling: Option<bool>,

    pub supports_microscope_drawings: Option<bool>,
    pub require_exact_source_paths: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Source {
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SourceBreakpoint {
    pub line: i64,
    pub condition: Option<String>,
    pub hit_condition: Option<String>,
    pub log_message: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SetBreakpointsArguments {
    pub source: Source,
    pub breakpoints: Option<Vec<SourceBreakpoint>>,

    pub lines: Option<Vec<i64>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FunctionBreakpoint {
    pub name: String,
    pub condition: Option<String>,
    pub hit_condition: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SetFunctionBreakpointsArguments {
    pub breakpoints: Vec<FunctionBreakpoint>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InstructionBreakpoint {
    pub instruction_reference: String,
    pub offset: Option<i64>,
    pub condition: Option<String>,
    pub hit_condition: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SetInstructionBreakpointsArguments {
    pub breakpoints: Vec<InstructionBreakpoint>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BreakpointLocationsArguments {
    pub source: Source,
    pub line: i64,
    pub end_line: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GotoTargetsArguments {
    pub source: Source,
    pub line: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GotoArguments {
    pub thread_id: i64,
    pub target_id: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DataBreakpointInfoArguments {
    pub variables_reference: Option<i64>,
    pub name: String,
    pub frame_id: Option<i64>,
    pub bytes: Option<i64>,
    pub as_address: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DataBreakpoint {
    pub data_id: String,
    pub access_type: Option<String>,

    pub mode: Option<String>,
    pub condition: Option<String>,
    pub hit_condition: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SetDataBreakpointsArguments {
    pub breakpoints: Vec<DataBreakpoint>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WriteMemoryArguments {
    pub memory_reference: String,
    pub offset: Option<i64>,
    pub allow_partial: Option<bool>,
    pub data: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SetVariableArguments {
    pub variables_reference: i64,
    pub name: String,
    pub value: String,
    pub format: Option<ValueFormat>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SetExpressionArguments {
    pub expression: String,
    pub value: String,
    pub frame_id: Option<i64>,
    pub format: Option<ValueFormat>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReadMemoryArguments {
    pub memory_reference: String,
    pub offset: Option<i64>,
    pub count: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DisassembleArguments {
    pub memory_reference: String,
    pub offset: Option<i64>,
    pub instruction_offset: Option<i64>,
    pub instruction_count: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModulesArguments {
    pub start_module: Option<i64>,
    pub module_count: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CompletionsArguments {
    pub frame_id: Option<i64>,
    pub text: String,
    pub column: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StackFrameFormat {
    pub parameters: Option<bool>,
    pub parameter_types: Option<bool>,
    pub parameter_names: Option<bool>,
    pub parameter_values: Option<bool>,
    pub line: Option<bool>,
    pub module: Option<bool>,
    pub hex: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExceptionFilterOptions {
    pub filter_id: String,
    pub condition: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SetExceptionBreakpointsArguments {
    pub filters: Vec<String>,
    pub filter_options: Option<Vec<ExceptionFilterOptions>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ThreadArguments {
    pub thread_id: i64,
    pub single_thread: Option<bool>,
    pub granularity: Option<String>,

    pub target_id: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StackTraceArguments {
    pub thread_id: i64,
    pub start_frame: Option<i64>,
    pub levels: Option<i64>,
    pub format: Option<StackFrameFormat>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScopesArguments {
    pub frame_id: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ValueFormat {
    pub hex: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VariablesArguments {
    pub variables_reference: i64,
    pub filter: Option<String>,
    pub start: Option<i64>,
    pub count: Option<i64>,
    pub format: Option<ValueFormat>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EvaluateArguments {
    pub expression: String,
    pub frame_id: Option<i64>,
    pub context: Option<String>,
    pub format: Option<ValueFormat>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DisconnectArguments {
    pub restart: Option<bool>,
    pub terminate_debuggee: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct SetValueFormatArguments {
    pub hex: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct ReloadViewsArguments {
    pub view_files: Vec<std::path::PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoveBreakpointArguments {
    pub id: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LocationsArguments {
    pub location_reference: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExceptionInfoArguments {
    pub thread_id: i64,
}

#[must_use]
pub fn address(reference: &str) -> Option<u64> {
    let reference = reference.trim();
    reference
        .strip_prefix("0x")
        .or_else(|| reference.strip_prefix("0X"))
        .map_or_else(
            || reference.parse().ok(),
            |digits| u64::from_str_radix(digits, 16).ok(),
        )
}

#[must_use]
pub fn offset(address: u64, offset: Option<i64>) -> Option<u64> {
    address.checked_add_signed(offset.unwrap_or(0))
}

#[expect(
    clippy::indexing_slicing,
    reason = "each index is masked to six bits, which index the 64-letter alphabet"
)]
pub(super) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);

    for chunk in bytes.chunks(3) {
        let word = chunk.iter().enumerate().fold(0_u32, |word, (index, byte)| {
            word | u32::from(*byte) << (16 - 8 * index)
        });

        for position in 0..4 {
            if position <= chunk.len() {
                text.push(char::from(
                    ALPHABET[(word >> (18 - 6 * position) & 63) as usize],
                ));
            } else {
                text.push('=');
            }
        }
    }

    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_tolerate_string_sequences_and_missing_or_null_arguments() {
        for (text, seq) in [
            (
                r#"{"seq":7,"type":"request","command":"threads"}"#,
                json!(7),
            ),
            (
                r#"{"seq":"7","type":"request","command":"threads","arguments":null}"#,
                json!("7"),
            ),
        ] {
            let Incoming::Request {
                seq: parsed,
                command,
                arguments,
            } = parse(text.as_bytes()).expect("request")
            else {
                panic!("not a request");
            };

            assert_eq!(
                (parsed, command.as_str(), arguments),
                (seq, "threads", json!({}))
            );
        }

        assert!(matches!(
            parse(br#"{"seq":1,"type":"event","event":"x"}"#),
            Err(MessageError::UnsupportedType(kind)) if kind == "event"
        ));
        assert!(matches!(
            parse(br#"{"seq":1,"type":"request"}"#),
            Err(MessageError::MissingCommand)
        ));
        assert!(matches!(parse(b"[1]"), Err(MessageError::NotAnObject)));
        assert!(matches!(parse(b"{"), Err(MessageError::Json(_))));
        assert_eq!(
            MessageError::request_seq(br#"{"seq":3,"command":"x"}"#),
            Some((json!(3), "x".to_owned()))
        );
    }

    #[test]
    fn errors_carry_a_body_and_escape_braces_in_their_format() {
        let response = Outgoing::Response {
            request_seq: json!(2),
            command: "evaluate".to_owned(),
            result: Err(ErrorBody::new("no member {x}")),
            binary: None,
        }
        .to_json(9);
        assert_eq!(
            response,
            json!({
                "seq": 9, "type": "response", "request_seq": 2, "success": false,
                "command": "evaluate", "message": "no member {x}",
                "body": {"error": {"id": 1, "format": "no member {{x}}", "showUser": false}},
            })
        );
        let event = Outgoing::Event {
            event: "initialized",
            body: Value::Null,
        }
        .to_json(1);
        assert_eq!(event["body"], json!({}));
    }
}
