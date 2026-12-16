# ADR 0031 — Closed registration and invitations for the auth router

- Status: **accepted** (2026-12-10), as part of the third dogfood run fixes.
- Evidence: `scratch-pos3/COMPARISON.md`, section E, missing feature 3: a shop needs
  closed registration, and a manager who invites staff.

## 1. Context

`onrush::auth::routes::<User>()` mounts an open `/register`. A shop, a back office or an
internal tool must not let a stranger make an account. The POS app solved it with a hand-written
sign-up that checked a shared code. It had no expiry, no single use, no list and no revoke.

The router already has the parts: signed tokens (`tokens`), a mailer, rate limiters, the account
actions (a locked transaction for each write) and a policy language for who may do what.

## 2. Options

**Where the mode lives.**

- A. An `AuthConfig` value `registration`. Chosen. It matches the other knobs (`require_confirmed`,
  `after_login`), and the router reads it where it builds its routes.
- B. A separate router type for each mode. Rejected: two entry points with the same other routes.
- C. A runtime check inside the register handler (a `404` from the handler). Rejected: the route
  would exist in `rush routes`, in the template linter and in the introspection.

**What `Closed` and `InviteOnly` do.** The router does not mount `/register`. The paths answer
`404`, as any unknown path. The login page does not link to them. `InviteOnly` adds no `/register`
that "needs a token": the invite page is the registration page, so one route holds the whole
flow.

**Who owns the invitation table.**

- A. The library owns a table. Rejected: no auth table is owned by the library (the recovery-code
  and passkey tables belong to the app, behind a trait), and a library table has no migration story
  that matches `rush db diff`.
- B. The app declares an invite model and a trait (`InviteRecord`). Chosen. The columns have fixed
  names, as `confirmed_at` has on the user. The model is a normal resource: it can be listed,
  withdrawn, filtered and given a policy with the tools that the app already knows.

**How the link is made.**

- A. A new token with its own framing. Rejected: the four HMAC codecs are deliberate, and a fifth
  is a new thing to audit.
- B. `tokens::issue(secret, "{model}.invite", invite_id, ttl)`, the same signed token as a reset
  link, plus the **digest** of the newest link on the row. Chosen. The digest makes the newest
  link the only link (a resend replaces it) and a leak of the table gives no usable link. This is
  the design of the reset link.

**How the invitation is used up.** The accept is an action of the user (`accept_invite`), a
collection action as `register` is. The body finds the row by the digest of the token, locks it
(`fetch_locked`), checks that it is open (not used, not withdrawn, not expired by the server
clock), marks it used and returns the changeset of the new user. The account and the mark share one
transaction. So two parallel accepts make one account, and a failed create (a taken email) leaves
the invitation open. The router checks the signed token first and shows a precise page. The body
decides again inside the transaction and gives one reply.

**The email of the new account.** It is the email of the invitation. The action has no email
argument, so a request cannot pick another. The body `put`s it. The body also puts the password
hash, the confirmation time (the link proved the address) and whatever `InviteRecord::grant`
adds. `grant` is how the app copies its own column (a role) from the invitation to the user. A
`readonly` column such as a role stays server-set: no form posts it.

**Who may invite.** The `invite` action is an action of the invite model, which is actor-aware
(`#[rush(actor)]` marks the sender). The router runs it **as the signed-in user**
(`repo.as_actor(actor)`), so `#[policy(action = invite)]`, the create rule and the owner stamp all
apply. The role pattern is `actor.has_role("manager")`. The action is `edges(none)`: the mail must
follow the row, and only the router (or `send_invite`) mails. An edge that ran the action alone
would create an invitation that nobody receives.

A model with no policy lets every signed-in user invite. That is the default of a collection
action of an actor-aware model. The generated policy refuses every user: the app must decide who
invites before `/invite` works.

The role in an invitation is also a privilege. The `invite` policy sees only the actor, and a
`validate` hook sees only the row. So a `#[policy(create)] fn(&Actor, &Invite) -> Access` judges
the role against the sender, on the new row, inside the transaction. An edit after the send would
escape that rule (a cashier invites a cashier, then edits the role, or moves the link to another
address). So `invite_routes_with` panics at boot when an edge can `create` or `update` the invite
model. The model declares `#[rush(operations(list, show))]`, and only the `invite` and `revoke`
actions write it.

## 3. Decision

- `AuthConfig::registration(Registration)`, `Registration::{Open, Closed, InviteOnly}`.
- `onrush::auth::invite` module: `InviteRecord`, `invite_routes_with::<U, I>(config)` and
  `send_invite`. Routes: `GET,POST /invite`, `GET /invite/{token}`, `POST /invite/accept`.
- Actions in `onrush::auth::actions`: `invite`, `accept_invite`, `revoke_invite`, with
  `run_invite` and `run_accept_invite`, `INVITE_TTL` (seven days) and `input::AcceptInvite`.
- The page of the link writes nothing (mail scanners fetch links). The accept needs the CSRF token
  and a rate limit as a sign-up does. The limit is the register limiter, keyed by peer. The
  sender has a limit (`invite_limiter`, 20 for each hour) keyed by user id.
- The pages: `auth/invite.html`, `auth/invite_send.html`, and the mail text
  `auth/invite_email.html`. An app file under `templates/auth/` wins. `rush eject auth` copies them.
- `rush gen auth --registration open|closed|invite`.

## 4. Consequences

- An app that does nothing keeps an open `/register`. No breaking change.
- `rush eject auth --controller` reads the mode from `src/lib.rs`. The copy of a closed or
  invite-only app has `OPEN_REGISTRATION = false`, so it mounts no `/register`.
- The expiry is the `expires_at` column that the `invite` action writes. The signed token carries
  the time that is left, so both clocks agree. There is no `ttl` knob on `AuthConfig`: the action
  has the one value.
- An invite model has no unique email. Two open invitations for one address can exist. The first
  accept wins. The second finds the address taken (`422`, the invitation stays open).
- `onrush-auth` depends on `serde` without a feature gate, because the sender page asks for
  `I: Serialize` (the derived form).
- The SQLite tests cannot show a lock race, as SQLite serializes writers. The action uses
  `fetch_locked`, so PostgreSQL serializes the two accepts on the invitation row.
