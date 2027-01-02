//! The `jotra-preview://` URL parser over a generated adversarial set.
//!
//! What has to hold for any URL is in `fuzz/checks/preview_url_parser.rs`, the
//! check the fuzz target runs. `fuzz_checks.rs` runs it over the committed
//! seeds, and this over hostile URLs built here.

#[path = "../../../fuzz/checks/preview_url_parser.rs"]
mod preview_url_parser;

#[test]
fn generated_adversarial_inputs_uphold_the_invariants() {
    // Structured fuzzing on stable: cross-product of schemes, scopes, and
    // hostile path fragments, plus raw control/encoding noise.
    let schemes = [
        "jotra-preview",
        "JOTRA-PREVIEW",
        "https",
        "jotra-workspace",
        "",
        "x",
    ];
    let scopes = ["chrome", "document", "attacker", "", "Chrome"];
    let fragments = [
        "",
        "/",
        "//",
        "/x",
        "/../x",
        "/..%2f",
        "/%2e%2e/",
        "/%2E%2E/",
        "/%252e%252e/",
        "/..\\x",
        "/foo%00bar",
        "/foo%2",
        "/foo%xx",
        "/C:%2Fwindows",
        "/a/b/c",
        "/./././",
        "/...",
        "/a%2fb",
        "/\u{202e}x",
        "/üñîçødé",
        "/x?q=1#h",
        "/x?../../y",
    ];

    for scheme in schemes {
        for scope in scopes {
            for frag in fragments {
                preview_url_parser::check(format!("{scheme}://{scope}{frag}").as_bytes());
            }
        }
    }

    // Raw byte-ish noise rendered as strings the webview could conceivably
    // hand us.
    for raw in [
        "\u{0}",
        "%",
        "%%",
        "%0",
        "%g0",
        "://",
        "jotra-preview:",
        "jotra-preview:/",
        "jotra-preview://",
        "jotra-preview://chrome",
        ":////",
        "jotra-preview://document/".repeat(1000).as_str(),
    ] {
        preview_url_parser::check(raw.as_bytes());
    }
}
