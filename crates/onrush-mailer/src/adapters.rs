//! The built-in transports.
//!
//! - [`LoggerAdapter`] — logs each email instead of sending it (the dev default).
//! - [`MemoryAdapter`] — captures sent emails in memory for test assertions.
//! - [`SendmailAdapter`] — pipes a real RFC 5322 message to a local `sendmail`
//!   binary; a working delivery path with no extra dependencies.
//!
//! Production transports that need a network/TLS stack (SMTP, SendGrid, SES,
//! Postmark, …) are intentionally **not** vendored here — they plug in via the
//! [`MailerAdapter`](crate::MailerAdapter) trait so the framework stays dependency-light.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use onrush_core::{Context, Error, Result};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::email::Email;
use crate::mailer::MailerAdapter;

/// Logs a one-line summary of each email (and, optionally, the full message) and
/// reports success without sending anything. The friendly default in development:
/// you see what *would* have gone out without configuring a real transport.
#[derive(Debug, Clone, Default)]
pub struct LoggerAdapter {
    log_body: bool,
}

impl LoggerAdapter {
    /// A logger that records just the subject and recipients.
    pub fn new() -> Self {
        LoggerAdapter { log_body: false }
    }

    /// Also log the full rendered message (at `DEBUG`). Handy for eyeballing the
    /// MIME output; avoid in production since bodies may contain personal data.
    pub fn with_body(mut self) -> Self {
        self.log_body = true;
        self
    }
}

#[async_trait]
impl MailerAdapter for LoggerAdapter {
    async fn deliver(&self, email: &Email) -> Result<()> {
        let to = email
            .recipients()
            .iter()
            .map(|m| m.address.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        tracing::info!(
            target: "onrush_mailer",
            subject = %email.subject,
            to = %to,
            "delivering email (logger adapter — not actually sent)"
        );
        if self.log_body {
            tracing::debug!(target: "onrush_mailer", message = %email.to_rfc822(), "email contents");
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "logger"
    }
}

/// Captures every delivered email in memory so tests can assert on what was sent.
///
/// Clones share the same backing store, so keep a handle when you build the
/// [`Mailer`](crate::Mailer):
///
/// ```
/// # use onrush_mailer::{Email, Mailer, MemoryAdapter};
/// # async fn run() -> onrush_core::Result<()> {
/// let mailbox = MemoryAdapter::new();
/// let mailer = Mailer::new(mailbox.clone()).with_default_from("app@x.com");
///
/// mailer.deliver(Email::new().to("u@x.com").subject("Hi").text("hello")).await?;
///
/// assert_eq!(mailbox.len(), 1);
/// assert_eq!(mailbox.last().unwrap().subject, "Hi");
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Default)]
pub struct MemoryAdapter {
    sent: Arc<Mutex<Vec<Email>>>,
}

impl MemoryAdapter {
    /// A fresh, empty in-memory mailbox.
    pub fn new() -> Self {
        MemoryAdapter::default()
    }

    /// A snapshot of every email delivered so far, in order.
    pub fn delivered(&self) -> Vec<Email> {
        self.lock().clone()
    }

    /// The most recently delivered email, if any.
    pub fn last(&self) -> Option<Email> {
        self.lock().last().cloned()
    }

    /// How many emails have been delivered.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether nothing has been delivered yet.
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// Forget all captured emails (e.g. between test cases).
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// Lock the store, recovering the inner `Vec` even if a previous holder panicked
    /// — a poisoned test mailbox shouldn't cascade into unrelated failures.
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Email>> {
        self.sent.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[async_trait]
impl MailerAdapter for MemoryAdapter {
    async fn deliver(&self, email: &Email) -> Result<()> {
        self.lock().push(email.clone());
        Ok(())
    }

    fn name(&self) -> &'static str {
        "memory"
    }
}

/// Delivers by piping the rendered message to a local `sendmail`-compatible binary
/// (the interface Postfix, exim, ssmtp, msmtp, … all expose). Recipients — including
/// `Bcc` — are passed as envelope arguments, so blind recipients never appear in the
/// message headers. Because those arguments are the MTA's own `argv`, delivery fails
/// (before the binary is spawned) for an envelope address that could be read as an
/// option instead: one that is empty, starts with `-`, or contains whitespace or
/// control characters.
///
/// This needs a working local MTA; it's a common production setup and the simplest
/// way to send real mail without a network client in-process.
#[derive(Debug, Clone)]
pub struct SendmailAdapter {
    program: String,
    timeout: Duration,
}

impl SendmailAdapter {
    /// Use `sendmail` from `PATH`.
    pub fn new() -> Self {
        SendmailAdapter {
            program: "sendmail".to_string(),
            timeout: Self::DEFAULT_TIMEOUT,
        }
    }

    /// How long one delivery (writing the message and waiting for the binary to
    /// exit) may take before the child is killed and the delivery fails: 30 s.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

    /// Override the delivery timeout ([`DEFAULT_TIMEOUT`](Self::DEFAULT_TIMEOUT)).
    /// A hung MTA is killed when it elapses, and the error is retryable like any
    /// other delivery failure.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Use a specific binary (e.g. `/usr/sbin/sendmail` or `msmtp`).
    pub fn program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    /// Build the argv (minus the program name). `-i` stops a lone `.` line from
    /// prematurely ending input; `-f` sets the envelope sender; `--` ends option
    /// parsing; the rest are the envelope recipients. Errors if the email somehow
    /// reaches us with no sender (the [`Mailer`](crate::Mailer) validates this
    /// first), or if any envelope address has a shape the MTA could read as
    /// something other than an address (see [`check_envelope_address`]).
    fn args(&self, email: &Email) -> Result<Vec<String>> {
        let from = email
            .from
            .as_ref()
            .ok_or_else(|| Error::internal("sendmail: email has no sender"))?;
        check_envelope_address(&from.address)?;
        // `--` before the recipients: even if an address slipped past the check
        // above, an MTA that honours the end-of-options marker can no longer read
        // one as an option (`-C<config>`, `-X<file>`, …).
        let mut args = vec![
            "-i".to_string(),
            "-f".to_string(),
            from.address.clone(),
            "--".to_string(),
        ];
        for recipient in email.recipients() {
            check_envelope_address(&recipient.address)?;
            args.push(recipient.address.clone());
        }
        Ok(args)
    }
}

impl Default for SendmailAdapter {
    fn default() -> Self {
        SendmailAdapter::new()
    }
}

/// Refuse an envelope address that the spawned MTA could parse as something other
/// than an address.
///
/// Recipients become raw `argv` entries, so an address such as `-X/var/www/shell.php`
/// would otherwise be handed to the MTA as an *option* — the classic sendmail
/// argument-injection path to an arbitrary file write. Apps do forward user-supplied
/// strings into [`Email::to`](crate::Email::to) / `cc` / `bcc`, so the transport
/// checks the shape itself rather than trusting its caller: an address must be
/// non-empty, must not start with `-`, and must not contain whitespace or control
/// characters (none of which can appear in an unquoted envelope address anyway).
fn check_envelope_address(address: &str) -> Result<()> {
    if address.is_empty()
        || address.starts_with('-')
        || address.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(Error::internal(format!(
            "sendmail: refusing to pass {address:?} to the MTA — an envelope address \
             must be non-empty, must not begin with `-` (the MTA would read it as an \
             option), and must not contain whitespace or control characters"
        )));
    }
    Ok(())
}

#[async_trait]
impl MailerAdapter for SendmailAdapter {
    async fn deliver(&self, email: &Email) -> Result<()> {
        let args = self.args(email)?;
        let message = email.to_rfc822();

        // The child is killed if this future is dropped, which is what the timeout
        // below does when a hung MTA never exits.
        let mut child = Command::new(&self.program)
            .args(&args)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .with_context(|| format!("sendmail: could not spawn `{}`", self.program))?;

        let run = async {
            // Take and drop the stdin handle so the child sees EOF and we can then wait.
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(message.as_bytes())
                    .await
                    .context("sendmail: writing message failed")?;
                stdin.shutdown().await.ok();
            }
            child
                .wait_with_output()
                .await
                .context("sendmail: waiting on process failed")
        };
        let output = tokio::time::timeout(self.timeout, run)
            .await
            .map_err(|_| {
                Error::internal(format!(
                    "sendmail: `{}` did not finish within {:?}; killed it",
                    self.program, self.timeout
                ))
            })??;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Error::internal(format!(
                "sendmail exited unsuccessfully ({}): {}",
                output.status,
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "sendmail"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn logger_reports_success() {
        let adapter = LoggerAdapter::new().with_body();
        let email = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("body");
        assert!(adapter.deliver(&email).await.is_ok());
        assert_eq!(adapter.name(), "logger");
    }

    #[tokio::test]
    async fn memory_captures_in_order_and_clears() {
        let mem = MemoryAdapter::new();
        assert!(mem.is_empty());

        for n in 0..3 {
            let email = Email::new()
                .from("a@x.com")
                .to("b@x.com")
                .subject(format!("n{n}"));
            mem.deliver(&email).await.unwrap();
        }
        assert_eq!(mem.len(), 3);
        assert_eq!(mem.delivered()[1].subject, "n1");
        assert_eq!(mem.last().unwrap().subject, "n2");

        mem.clear();
        assert!(mem.is_empty());
    }

    #[test]
    fn sendmail_args_set_envelope_sender_and_all_recipients() {
        let email = Email::new()
            .from(("App", "app@x.com"))
            .to("to@x.com")
            .cc("cc@x.com")
            .bcc("bcc@x.com");
        let args = SendmailAdapter::new().args(&email).unwrap();
        // `-i -f app@x.com -- to@x.com cc@x.com bcc@x.com` — note the envelope sender
        // is the bare address, bcc is present in the envelope, and `--` separates the
        // options from the recipients.
        assert_eq!(
            args,
            vec![
                "-i",
                "-f",
                "app@x.com",
                "--",
                "to@x.com",
                "cc@x.com",
                "bcc@x.com"
            ]
        );
    }

    #[tokio::test]
    async fn sendmail_refuses_an_option_shaped_recipient() {
        // A user-supplied recipient that would be read as a sendmail *option*
        // (`-X<file>` writes a transcript to an arbitrary path) is rejected before
        // the MTA is spawned — for `to`, `cc`, `bcc`, and the sender alike.
        for email in [
            Email::new().from("app@x.com").to("-X/var/www/shell.php"),
            Email::new().from("app@x.com").cc("-C/tmp/evil.cf"),
            Email::new().from("app@x.com").bcc("-X/tmp/out"),
            Email::new().from("-X/tmp/out").to("user@x.com"),
        ] {
            let err = SendmailAdapter::new().args(&email).unwrap_err();
            assert!(format!("{err}").contains("refusing to pass"), "got: {err}");
            // …and the whole delivery fails rather than reaching the binary.
            let err = SendmailAdapter::new().deliver(&email).await.unwrap_err();
            assert!(format!("{err}").contains("refusing to pass"), "got: {err}");
        }
    }

    #[test]
    fn sendmail_refuses_addresses_with_whitespace_control_chars_or_nothing_in_them() {
        for bad in ["", " ", "user@x.com extra", "user@x.com\r\nRCPT", "a\u{0}b"] {
            let email = Email::new().from("app@x.com").to(bad);
            assert!(
                SendmailAdapter::new().args(&email).is_err(),
                "accepted {bad:?} as an envelope address"
            );
        }
        // Ordinary addresses — including a bare local user, which a local MTA
        // delivers happily — still pass.
        for good in ["user@x.com", "root", "first.last+tag@sub.example.co.uk"] {
            let email = Email::new().from("app@x.com").to(good);
            assert!(
                SendmailAdapter::new().args(&email).is_ok(),
                "rejected {good:?}"
            );
        }
    }

    /// A `sendmail` stub that ignores its input and sleeps; `exec` makes the
    /// sleep the child itself, so killing the child leaves nothing behind.
    /// Linux only: the liveness check reads `/proc`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn sendmail_times_out_against_a_hung_binary_and_kills_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("onrush-sendmail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("sendmail-stub");
        let pid_file = dir.join("pid");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let adapter = SendmailAdapter::new()
            .program(stub.display().to_string())
            // Long enough for a loaded machine to start /bin/sh and record the pid.
            .timeout(Duration::from_millis(500));
        let email = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("body");
        // A freshly written executable can be briefly "busy" (ETXTBSY): a process another test
        // forks at the same moment inherits our write descriptor until its own exec closes it.
        // That is a test-harness race, not the adapter's behaviour, so retry the spawn.
        let mut attempts = 0;
        let (started, err) = loop {
            let started = std::time::Instant::now();
            let err = adapter.deliver(&email).await.unwrap_err();
            if format!("{err}").contains("Text file busy") && attempts < 50 {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            break (started, err);
        };
        // A loaded machine may start /bin/sh late: wait for the pid file rather than assume it.
        let mut pid_text = String::new();
        for _ in 0..200 {
            if let Ok(t) = std::fs::read_to_string(&pid_file)
                && !t.trim().is_empty()
            {
                pid_text = t;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            format!("{err}").contains("did not finish within"),
            "got: {err}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        // On a loaded runner the timeout can kill the child before /bin/sh
        // reaches its first line, so no pid is ever written. The timeout then
        // did its job, and there is no process left to check.
        let Ok(pid) = pid_text.trim().parse::<u32>() else {
            return;
        };

        // kill_on_drop: the child must be gone (or a not-yet-reaped zombie).
        let alive = |pid: u32| match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => false,
            Ok(stat) => {
                stat.rsplit(')')
                    .next()
                    .and_then(|r| r.trim().chars().next())
                    != Some('Z')
            }
        };
        for _ in 0..100 {
            if !alive(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(pid), "sendmail child {pid} survived the timeout");
    }

    #[test]
    fn sendmail_defaults_to_a_30_second_timeout() {
        assert_eq!(SendmailAdapter::new().timeout, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn sendmail_reports_a_clear_error_for_a_missing_binary() {
        let adapter = SendmailAdapter::new().program("definitely-not-a-real-sendmail-binary");
        let email = Email::new()
            .from("a@x.com")
            .to("b@x.com")
            .subject("Hi")
            .text("body");
        let err = adapter.deliver(&email).await.unwrap_err();
        assert!(format!("{err}").contains("could not spawn"), "got: {err}");
    }
}
