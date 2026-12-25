// The vendored EasyTier crate is outside the workspace. Run its policy tests
// under both workspace and embedded-easytier CI without making network calls.
#[path = "../../../vendor/easytier/easytier/src/common/tcp_probe_policy.rs"]
mod tcp_probe_policy;
