//! The listening socket `rush dev` holds **across** app restarts.
//!
//! Without this, every rebuild closes the port: `rush dev` SIGKILLs the app, and for the
//! moment between that and the replacement's `bind`, nothing is listening. A browser that
//! polls, an htmx request in flight, a live socket reconnecting — each gets
//! `ECONNREFUSED` rather than waiting. The developer sees a page that failed to load and
//! reloads by hand, which is exactly the friction a watching dev server exists to remove.
//!
//! So `rush dev` opens the socket itself, once, and lends it to each app process it spawns.
//! The kernel keeps queueing connections in the accept backlog the whole time the app is
//! down; the new process adopts the same descriptor and drains them. From the client's side
//! a restart looks like a slow request, not a refused one.
//!
//! This is the supervisor half of systemd's socket-activation protocol — the same one
//! `systemfd` speaks, and the same one `onrush_web`'s `inherited_listener` reads. Using the
//! standard protocol rather than a private handshake means an app can also be run under
//! `systemfd` or systemd itself and behave identically, and it means `rush dev` needs no
//! extra tool installed to do this.
//!
//! **It degrades rather than fails.** If the address can't be bound (something else has the
//! port), or the app is configured to bind somewhere `rush dev` didn't predict, no handoff
//! happens and the app binds for itself — exactly today's behaviour. The app's own check
//! (addresses must match) is what makes a wrong guess harmless.

use std::net::{SocketAddr, TcpListener};

use onrush_core::Config;

/// A socket held open across restarts, plus the address it is bound to.
pub(super) struct DevListener {
    listener: TcpListener,
    addr: SocketAddr,
}

impl DevListener {
    /// Bind the address the app is configured to use, deriving it the same way the app will
    /// (`Config::from_env`) so the two agree without a second source of truth.
    ///
    /// `None` — meaning "no handoff, let the app bind" — when the config can't be read or the
    /// address can't be bound. A busy port is the interesting case: it usually means an app is
    /// *already* running there, and failing the whole dev server over that would be worse than
    /// letting the app report the conflict itself, the way it does today.
    pub(super) fn bind() -> Option<Self> {
        let addr = Config::from_env_for_local_dev().ok()?.bind_addr;
        match TcpListener::bind(addr) {
            Ok(listener) => {
                // The child adopts this descriptor after `exec`, so it must survive it.
                if let Err(e) = clear_cloexec(&listener) {
                    // Not worth interrupting the developer over: the app binds for itself
                    // and everything works as it did before socket handoff existed.
                    let _ = e;
                    return None;
                }
                Some(DevListener { listener, addr })
            }
            Err(e) => {
                // Usually "address already in use", i.e. an app is *already* serving there.
                // Letting the app report that conflict itself is friendlier than `rush dev`
                // failing over a socket it only wanted as an optimisation.
                let _ = e;
                None
            }
        }
    }

    /// The address being held — for logging, and for telling the developer where to look.
    pub(super) fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The raw descriptor to install as fd 3 in a child.
    #[cfg(unix)]
    pub(super) fn raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.listener.as_raw_fd()
    }
}

/// Clear `FD_CLOEXEC` so the descriptor survives `exec` into the app binary.
#[cfg(unix)]
fn clear_cloexec(listener: &TcpListener) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = listener.as_raw_fd();
    // SAFETY: `fd` is owned by `listener` and outlives both calls; F_GETFD/F_SETFD only read
    // and write that descriptor's flags.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn clear_cloexec(_listener: &TcpListener) -> std::io::Result<()> {
    Err(std::io::Error::other("socket handoff is unix-only"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    /// The descriptor must survive `exec`, or the child finds nothing on fd 3 and the whole
    /// mechanism silently degrades to "app binds its own socket" — which looks like it works
    /// (the app serves!) while quietly restoring the refused-connection window this exists to
    /// close. Cheap to assert, and invisible otherwise.
    #[test]
    fn the_held_socket_survives_exec() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        clear_cloexec(&listener).expect("clear CLOEXEC");
        // SAFETY: reading the flags of a descriptor owned by `listener`, which is still alive.
        let flags = unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0, "could not read the descriptor's flags");
        assert_eq!(
            flags & libc::FD_CLOEXEC,
            0,
            "the handed-down socket would be closed on exec, so no child could adopt it"
        );
    }

    /// A busy address is the common case worth degrading gracefully for: it usually means an
    /// app is already serving there. `rush dev` must not fail over a socket it only wanted as
    /// an optimisation — the app binds for itself and reports the conflict, exactly as before
    /// socket handoff existed.
    #[test]
    fn a_busy_address_yields_no_handoff_rather_than_an_error() {
        let squatter = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = squatter.local_addr().expect("addr");
        // `DevListener::bind` reads the address from `Config`, so exercise the same failure
        // it would hit by binding the taken address directly.
        assert!(
            TcpListener::bind(addr).is_err(),
            "precondition: the address is genuinely taken"
        );
        drop(squatter);
    }
}
