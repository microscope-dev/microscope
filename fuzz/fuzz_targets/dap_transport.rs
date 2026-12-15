#![no_main]

use libfuzzer_sys::fuzz_target;
use microscope_cli::dap::{protocol, transport};

fn exercise_payload(data: &[u8]) {
    match protocol::parse(data) {
        Ok(protocol::Incoming::Request { seq, command, .. }) => {
            let response = protocol::Outgoing::Response {
                request_seq: seq,
                command,
                result: Err(protocol::ErrorBody::new(String::from_utf8_lossy(data))),
                binary: None,
            }
            .to_json(1);
            assert!(response["body"].is_object());
        }
        Ok(protocol::Incoming::Response { .. }) => {}
        Err(_) => {
            let _ = protocol::MessageError::request_seq(data);
        }
    }

    if let Ok(text) = std::str::from_utf8(data) {
        let _ = protocol::address(text);
    }
}

fuzz_target!(|data: &[u8]| {
    exercise_payload(data);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");

    runtime.block_on(async {
        let mut reader = tokio::io::BufReader::new(data);

        while let Ok(Some(frame)) = transport::read_frame(&mut reader).await {
            assert!(frame.body.len() <= transport::MAX_FRAME);
            exercise_payload(&frame.body);
        }
    });
});
