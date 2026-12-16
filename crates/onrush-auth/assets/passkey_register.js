(function() {
  var form = document.querySelector('form[action="/mfa/passkeys/register/begin"]');
  var status = document.getElementById('passkey-register-status');
  if (!form) return;
  if (!window.PublicKeyCredential) {
    if (status) status.textContent = "This browser doesn't support passkeys.";
    return;
  }
  form.addEventListener('submit', async function(ev) {
    ev.preventDefault();
    var data = new FormData(form);
    var csrf = data.get('_csrf_token');
    var password = data.get('password');
    var nickname = data.get('nickname');
    status.textContent = 'Verifying your password…';
    try {
      var beginResp = await fetch('/mfa/passkeys/register/begin', {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-csrf-token': csrf },
        body: JSON.stringify({ password: password }),
      });
      if (!beginResp.ok) {
        var err = await beginResp.json().catch(function() { return {}; });
        status.textContent = err.error || 'That password was not accepted.';
        return;
      }
      var options = await beginResp.json();
      status.textContent = 'Follow your browser/device prompt…';
      options.publicKey.challenge = onrushPasskeyB64urlToBuf(options.publicKey.challenge);
      options.publicKey.user.id = onrushPasskeyB64urlToBuf(options.publicKey.user.id);
      (options.publicKey.excludeCredentials || []).forEach(function(c) {
        c.id = onrushPasskeyB64urlToBuf(c.id);
      });
      var created = await navigator.credentials.create({ publicKey: options.publicKey });
      var credential = {
        id: created.id,
        rawId: onrushPasskeyBufToB64url(created.rawId),
        type: created.type,
        response: {
          attestationObject: onrushPasskeyBufToB64url(created.response.attestationObject),
          clientDataJSON: onrushPasskeyBufToB64url(created.response.clientDataJSON),
        },
      };
      var finishResp = await fetch('/mfa/passkeys/register/finish', {
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-csrf-token': csrf },
        body: JSON.stringify({ nickname: nickname, credential: credential }),
      });
      var result = await finishResp.json().catch(function() { return { ok: false }; });
      if (finishResp.ok && result.ok) {
        window.location = result.redirect || '/mfa/passkeys';
      } else {
        status.textContent = result.error || 'That passkey could not be registered.';
      }
    } catch (err) {
      status.textContent = 'Passkey registration was cancelled or failed.';
    }
  });
})();
