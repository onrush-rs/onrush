(function() {
  var btn = document.getElementById('passkey-challenge-btn');
  var status = document.getElementById('passkey-challenge-status');
  if (!btn || !window.PublicKeyCredential) {
    if (btn) btn.disabled = true;
    return;
  }
  var csrf = btn.dataset.csrf;
  btn.addEventListener('click', async function() {
    status.textContent = 'Waiting for your passkey…';
    try {
      var beginResp = await fetch('/mfa/challenge/passkey/begin', {
        method: 'POST',
        headers: { 'x-csrf-token': csrf },
      });
      if (!beginResp.ok) { status.textContent = 'No passkey is available for this account.'; return; }
      var options = await beginResp.json();
      options.publicKey.challenge = onrushPasskeyB64urlToBuf(options.publicKey.challenge);
      options.publicKey.allowCredentials = (options.publicKey.allowCredentials || []).map(function(c) {
        return Object.assign({}, c, { id: onrushPasskeyB64urlToBuf(c.id) });
      });
      var assertion = await navigator.credentials.get({ publicKey: options.publicKey });
      var body = {
        id: assertion.id,
        rawId: onrushPasskeyBufToB64url(assertion.rawId),
        type: assertion.type,
        response: {
          authenticatorData: onrushPasskeyBufToB64url(assertion.response.authenticatorData),
          clientDataJSON: onrushPasskeyBufToB64url(assertion.response.clientDataJSON),
          signature: onrushPasskeyBufToB64url(assertion.response.signature),
          userHandle: assertion.response.userHandle ? onrushPasskeyBufToB64url(assertion.response.userHandle) : null,
        },
      };
      var finishResp = await fetch('/mfa/challenge/passkey/finish', {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-csrf-token': csrf },
        body: JSON.stringify(body),
      });
      var result = await finishResp.json().catch(function() { return { ok: false }; });
      if (finishResp.ok && result.ok) {
        window.location = result.redirect || '/dashboard';
      } else {
        status.textContent = 'That passkey could not be verified.';
      }
    } catch (err) {
      status.textContent = 'Passkey authentication was cancelled or failed.';
    }
  });
})();
