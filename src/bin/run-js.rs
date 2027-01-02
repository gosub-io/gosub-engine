use std::env::args;
use std::sync::Arc;

use gosub_interface::script::{ConsoleLevel, ScriptErrorKind, ScriptHost, ScriptOrigin, ScriptValue};
use gosub_js_host::{JsHost, ScriptLimits};
use gosub_js_v8::V8;
use gosub_shared::types::Result;

/// The heap size at which the script is ended: the engine's default for a page.
const HEAP_BYTES: usize = 512 * 1024 * 1024;

fn main() -> Result<()> {
    eprintln!(
        "{} v{} - execute a JavaScript file in V8 with a page's console (no DOM) and print the result",
        env!("CARGO_BIN_NAME"),
        env!("CARGO_PKG_VERSION")
    );

    let Some(file) = args().nth(1) else {
        eprintln!("Usage: run-js <file>");
        return Ok(());
    };

    let mut host = JsHost::<V8>::new(
        ScriptLimits {
            heap_bytes: HEAP_BYTES,
            single_threaded: false,
        },
        Arc::new(|level, text| match level {
            ConsoleLevel::Warn | ConsoleLevel::Error => eprintln!("{text}"),
            ConsoleLevel::Log | ConsoleLevel::Info | ConsoleLevel::Debug => println!("{text}"),
        }),
    )?;

    let code = std::fs::read_to_string(&file)?;
    let origin = ScriptOrigin {
        url: file,
        line: 0,
        element: None,
        muted_errors: false,
    };

    // As a page's script: its promise jobs run after it, also when it threw, but not when
    // it was ended.
    let result = host.execute(&code, &origin);
    let jobs = match &result {
        Err(e) if e.kind != ScriptErrorKind::Exception => Ok(()),
        _ => host.microtask_checkpoint(),
    };

    println!("Got Value: {}", text(result?));
    jobs?;

    Ok(())
}

/// `value` as text; an object as its JSON.
fn text(value: ScriptValue) -> String {
    match value {
        ScriptValue::Undefined => "undefined".to_owned(),
        ScriptValue::Null => "null".to_owned(),
        ScriptValue::Bool(b) => b.to_string(),
        ScriptValue::Number(n) => n.to_string(),
        ScriptValue::String(s) | ScriptValue::Json(s) => s,
    }
}
