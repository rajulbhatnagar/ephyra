// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

// A worker for the LLVM child test, built by the test with rustc alone (no crates) and
// continuous-mode coverage. It speaks ephyra's JSON lines for string inputs without
// quotes or escapes, and aborts on the input `crash`. It runs no ephyra code.

mod classify;

use std::io::{
    BufRead,
    Write,
};

fn main() {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { return };
        let id: String = line
            .split("\"id\":")
            .nth(1)
            .unwrap_or("")
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let input =
            line.split("\"input\":\"").nth(1).and_then(|s| s.split('"').next()).unwrap_or("");
        if input == "crash" {
            eprintln!("child: aborting on request {id}");
            std::process::abort();
        }
        let output = classify::classify(input);
        let reply = writeln!(out, "{{\"id\":{id},\"output\":\"{output}\"}}");
        if reply.and_then(|()| out.flush()).is_err() {
            return;
        }
    }
    // Work after the last request, which is no input's.
    if std::env::args().count() < 5 {
        eprintln!("child: stdin closed");
    }
}
