// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

// The code under test of the LLVM child test: compiled into the child by rustc, and into
// ephyra's own test binary, so the child's per-input coverage can be compared with an
// in-process run of the same code.

/// What `s` looks like.
pub fn classify(s: &str) -> &'static str {
    if s.is_empty() {
        return "empty";
    }
    let mut digits = 0;
    for c in s.chars() {
        if c.is_ascii_digit() {
            digits += 1;
        }
    }
    if digits == s.len() {
        if s.len() > 3 { "bignum" } else { "num" }
    } else if s.contains('@') {
        if s.ends_with(".com") { "email.com" } else { "email" }
    } else if s.starts_with("http") {
        "url"
    } else {
        "other"
    }
}
