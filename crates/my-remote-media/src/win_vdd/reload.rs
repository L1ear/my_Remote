//! Windows 接受启用请求后，仍须独立验证驱动接口。
use anyhow::{Context, Result};

pub(super) fn enable_and_verify(
    mut enable: impl FnMut(bool) -> Result<()>,
    mut wait_ready: impl FnMut() -> bool,
) -> Result<()> {
    let mut attempt = |retry| {
        enable(retry).context("Windows 未能启用 ParsecVDA")?;
        anyhow::ensure!(wait_ready(), "ParsecVDA 启用后未能稳定响应版本探测");
        Ok::<_, anyhow::Error>(())
    };
    if let Err(first) = attempt(false) {
        tracing::warn!("首次启用失败，仅重试启用，不再次禁用设备: {first:#}");
        attempt(true).with_context(|| format!("ParsecVDA 重试仍失败，首次错误为 {first:#}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_enable_without_a_live_interface_is_an_error() {
        assert!(enable_and_verify(|_| Ok(()), || false).is_err());
    }

    #[test]
    fn timeout_retries_only_enable_and_checks_again() {
        let mut attempts = 0;
        let mut probes = 0;
        enable_and_verify(
            |retry| {
                assert_eq!(retry, attempts > 0);
                attempts += 1;
                Ok(())
            },
            || {
                probes += 1;
                probes == 2
            },
        )
        .unwrap();
        assert_eq!((attempts, probes), (2, 2));
    }

    #[test]
    fn immediate_success_does_not_restart_again() {
        let mut attempts = 0;
        enable_and_verify(
            |retry| {
                assert_eq!(retry, attempts > 0);
                attempts += 1;
                Ok(())
            },
            || true,
        )
        .unwrap();
        assert_eq!(attempts, 1);
    }

    #[test]
    fn rejected_requests_stop_after_two_attempts() {
        let mut attempts = 0;
        let result = enable_and_verify(
            |retry| {
                assert_eq!(retry, attempts > 0);
                attempts += 1;
                anyhow::bail!("denied")
            },
            || panic!("no accepted enable"),
        );
        assert_eq!(attempts, 2);
        assert!(format!("{:#}", result.unwrap_err()).contains("denied"));
    }
}
