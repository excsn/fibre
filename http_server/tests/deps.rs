//! The client and the server compile apart: neither pulls the other in, nor the other side of `ureq-proto`.

use std::process::Command;

/// `cargo tree` of `package` with all its features, normal dependencies and the features each enables.
fn tree(package: &str) -> String {
  let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
  let out = Command::new(env!("CARGO"))
    .args(["tree", "--offline", "-p", package, "--all-features", "-e", "normal,features", "--prefix", "none"])
    .current_dir(workspace)
    .output()
    .expect("cargo tree runs");
  assert!(out.status.success(), "cargo tree -p {package} failed: {}", String::from_utf8_lossy(&out.stderr));
  String::from_utf8(out.stdout).unwrap()
}

fn has_crate(tree: &str, name: &str) -> bool {
  tree.lines().any(|l| l.starts_with(&format!("{name} v")))
}

#[test]
fn the_server_pulls_in_no_client_code() {
  let t = tree("fibre_http_server");
  assert!(has_crate(&t, "fibre_http_core"), "the tree was read:\n{t}");
  assert!(!has_crate(&t, "fibre_http"), "fibre_http_server depends on the client:\n{t}");
  assert!(!t.contains("ureq-proto feature \"client\""), "fibre_http_server turns on ureq-proto's client");
}

#[test]
fn the_client_pulls_in_no_server_code() {
  let t = tree("fibre_http");
  assert!(has_crate(&t, "fibre_http_core"), "the tree was read:\n{t}");
  assert!(!has_crate(&t, "fibre_http_server"), "fibre_http depends on the server:\n{t}");
  assert!(!t.contains("ureq-proto feature \"server\""), "fibre_http turns on ureq-proto's server");
}
