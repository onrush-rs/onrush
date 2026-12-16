
(function(){
  'use strict';

  // ---- The page's single shared connection (protocol v2: multiplexed) -------
  // Every [data-rush-live] element shares ONE WebSocket. Each element joins over
  // it with a client-generated instance ref; render/event/error/redirect frames
  // all carry the ref, so N widgets cost one socket instead of N.

  var PING_EVERY = 30000;   // keepalive interval; defeats proxy idle timeouts (nginx: 60s)
  var STALE_AFTER = 90000;  // no server traffic for this long -> connection is dead, recycle it
  var BACKOFF_BASE = 500, BACKOFF_CAP = 30000;

  var refSeq = 0;  // instance refs: r1, r2, ... unique for the page's lifetime
  var conn = null; // the single shared connection, created by the first mount

  function connection(){
    if (!conn) conn = {
      ws: null,
      refs: {},          // ref -> mount state: every view joined (or joining)
      attempts: 0,       // consecutive failed connects, drives the socket backoff
      lastSeen: 0,       // last traffic from the server, for staleness detection
      navigating: false, // a redirect arrived: the page is leaving, don't reconnect
      pingTimer: null,
      retryTimer: null
    };
    return conn;
  }

  function backoff(attempts){
    var base = Math.min(BACKOFF_CAP, BACKOFF_BASE * Math.pow(2, attempts));
    return base / 2 + Math.random() * (base / 2); // jitter: 50-100% of the step
  }

  // The refs still worth serving — a fatal join error marks a ref dead for good.
  function liveStates(c){
    var out = [];
    for (var r in c.refs) if (!c.refs[r].dead) out.push(c.refs[r]);
    return out;
  }

  // ---- Mounting -------------------------------------------------------------

  // Join every [data-rush-live] element under `root` (default: the document).
  function mountAll(root){
    (root || document).querySelectorAll('[data-rush-live]').forEach(mount);
  }

  function mount(el){
    if (el.__rushLive) return; // one join (and one set of listeners) per element
    var c = connection();
    var state = {
      el: el,
      ref: 'r' + (++refSeq),
      view: el.getAttribute('data-rush-live'),
      // The session's CSRF token, embedded by `live_mount`. Sent in the join frame so
      // the server can verify this socket belongs to the page's session (anti-CSWSH).
      csrf: el.getAttribute('data-rush-csrf') || '',
      // Per-instance mount params, verbatim — the server checks their grant digest.
      params: el.getAttribute('data-rush-params'),
      // Stateless HMAC over (view, params, CSRF), so mounts swapped in after the
      // socket opened still verify without a session grant.
      paramsSig: el.getAttribute('data-rush-params-sig'),
      // The locale of the request that rendered the container. The signature covers it.
      locale: el.getAttribute('data-rush-locale'),
      dead: false,       // permanently stopped (fatal join error / element removed)
      joinAttempts: 0,   // failed mounts for this ref, drives its rejoin backoff
      rejoinTimer: null,
      patched: false,    // a patch arrived for THIS ref: its own reconnect must reload, not rejoin
      hookRefSeq: 0,        // per-view counter for this.pushEvent's hook_ref
      hookReplies: {},      // hook_ref -> callback, awaiting this.pushEvent's reply
      hookListeners: {},    // event name -> [callback, ...] registered via this.handleEvent
      joined: false,        // this ref's join frame has been sent (see sendJoin)
      pendingHookPushes: [], // pushEvent frames from a mounted() that fired before joined
      uploadSlots: {},      // name -> {ticket, maxEntries, maxSize, accept}, from 'uploadslots' frames
      uploadRefSeq: 0,      // per-view counter for POST /live/uploads' entry_ref field
      pendingLoading: []    // {el, cls} pairs awaiting a reply, cleared by clearLoading
    };
    el.__rushLive = state;
    c.refs[state.ref] = state;
    bindEvents(state);
    runHooks(state, el); // server-rendered [rush-hook] elements mount their JS immediately
    if (c.ws && c.ws.readyState === 1) sendJoin(c, state);
    else connect(c); // opens the shared socket; no-op while one is already connecting
  }

  // Stop a mount (the element left the DOM): tell the server to drop its view,
  // and close the shared socket when this was the last live one.
  function teardown(state){
    state.dead = true;
    clearTimeout(state.rejoinTimer);
    var c = conn;
    if (c) {
      delete c.refs[state.ref];
      if (c.ws && c.ws.readyState === 1) c.ws.send(JSON.stringify({t:'leave', ref: state.ref}));
      if (!liveStates(c).length) {
        clearTimeout(c.retryTimer);
        if (c.ws && c.ws.readyState < 2) c.ws.close();
        else conn = null; // socket already down: a future mount starts fresh
      }
    }
    state.el.__rushLive = null; // allow a fresh mount if it's re-inserted
  }

  // ---- Connection: keepalive + reconnect with backoff and jitter ------------

  function connect(c){
    if (c.ws && c.ws.readyState < 2) return; // already CONNECTING or OPEN
    var proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
    var ws = new WebSocket(proto + '//' + location.host + '/live/websocket');
    c.ws = ws;

    ws.onopen = function(){
      c.lastSeen = Date.now();
      // (Re)join EVERY live element over the fresh socket: the server mounts
      // fresh state and its renders morph over whatever the DOM shows now.
      liveStates(c).forEach(function(state){ sendJoin(c, state); });
      c.pingTimer = setInterval(function(){
        if (Date.now() - c.lastSeen > STALE_AFTER) { ws.close(); return; }
        if (ws.readyState === 1) ws.send(JSON.stringify({t:'ping'}));
      }, PING_EVERY);
    };

    ws.onmessage = function(ev){
      c.lastSeen = Date.now();
      var msg;
      try { msg = JSON.parse(ev.data); } catch (_) { return; }
      if (msg.t === 'pong') return; // keepalive reply; the lastSeen update is its whole job
      var state = c.refs[msg.ref];
      if (!state) return; // a frame for a ref we've already left
      // Any frame for this ref means its round trip settled — clear whichever
      // rush-*-loading classes are still on from whatever triggered it.
      clearLoading(state);
      if (msg.t === 'render') {
        c.attempts = 0;         // a render proves the connection works: reset both backoffs
        state.joinAttempts = 0;
        state.el.classList.remove('rush-live-disconnected');
        state.el.removeAttribute('data-rush-error');
        // On a reconnect the server re-mounted this view from scratch (its state
        // was lost with the old connection), so the stream items we accumulated
        // are stale — clear them before the resync render so a re-seed (stream
        // ops the fresh mount queues) starts from a clean, non-colliding list.
        var wasResync = state.resync;
        if (wasResync) { resetStreams(state.el); state.resync = false; }
        // Form recovery: normally only the FOCUSED control's live value beats
        // the server's (the user is mid-edit there); every other control syncs
        // to the server's render, since the server's in-memory state is the
        // more authoritative one. On a resync render that assumption inverts —
        // the fresh mount has NO memory of anything typed before the drop, so
        // every control's current DOM value is unsent user work, not stale
        // state, and all of it (not just the focused control) must survive.
        morph(state.el, msg.html, wasResync);
        runHooks(state, state.el, true);   // stream items' hooks fire via applyStream, not here
      } else if (msg.t === 'stream') {
        c.attempts = 0; state.joinAttempts = 0;   // like a render, this proves liveness
        applyStream(state, msg.ops);
      } else if (msg.t === 'reply') {
        // Answers exactly the this.pushEvent(...) call that sent hook_ref.
        var replyCb = state.hookReplies[msg.hook_ref];
        if (replyCb) { delete state.hookReplies[msg.hook_ref]; replyCb(msg.payload); }
      } else if (msg.t === 'pushevent') {
        // Server -> every hook on this view that registered this.handleEvent(msg.event, ...).
        var listeners = state.hookListeners[msg.event];
        if (listeners) listeners.slice().forEach(function(cb){ cb(msg.payload); });
      } else if (msg.t === 'uploadslots') {
        // Config + signed ticket for slot(s) declared via Socket::allow_upload,
        // learned here rather than from render()'s HTML (render has no Socket).
        msg.slots.forEach(function(s){
          state.uploadSlots[s.name] = {
            ticket: s.ticket, maxEntries: s.max_entries, maxSize: s.max_size, accept: s.accept
          };
        });
      } else if (msg.t === 'redirect') {
        c.navigating = true; // navigation tears the page down; don't reconnect under it
        location.assign(msg.to);
      } else if (msg.t === 'patch') {
        // Update the address bar without navigating; the accompanying render/stream
        // frames (sent from the same callback) already updated the DOM.
        history[msg.replace ? 'replaceState' : 'pushState'](null, '', msg.to);
        state.patched = true;
      } else if (msg.t === 'error') {
        // Dev frames carry a reason to show; prod join failures arrive with the
        // bare code — the same information v1's close frames carried.
        if (msg.reason) {
          console.error('[onrush-live] view "' + state.view + '": ' + msg.reason);
          state.el.setAttribute('data-rush-error', msg.reason);
        }
        if (msg.fatal) {
          // The per-ref equivalent of the old 44xx close codes: rejoining can
          // never succeed, so only this ref dies — the socket and every other
          // view on it keep working, and reconnects never re-join it.
          state.dead = true;
          if (msg.reason) {
            var box = document.createElement('div');
            box.className = 'rush-live-error';
            box.textContent = 'live view "' + state.view + '" failed: ' + msg.reason;
            state.el.replaceChildren(box);
          } else if (msg.code === 4403) {
            // A prod join (first or rejoin) refused as forbidden: the page's CSRF token or params grant
            // is stale (a login in another tab, an evicted grant) and rejoining can never
            // fix that. Reload once -- guarded, so a page refused even when fresh can't
            // loop -- and otherwise say so, since prod frames carry no reason.
            state.el.classList.remove('rush-live-disconnected');
            if (reloadOnce()) {
              c.retryTimer = setTimeout(function(){ location.reload(); }, backoff(c.attempts++));
            } else {
              var stale = document.createElement('div');
              stale.className = 'rush-live-error';
              stale.textContent = 'This part of the page is out of date. Reload to continue.';
              state.el.replaceChildren(stale);
            }
          }
          if (!liveStates(c).length && c.ws && c.ws.readyState === 1) c.ws.close(); // nothing left to serve
        } else if (msg.code) {
          // Join-level but transient (the view's mount panicked): retry this
          // ref's join with backoff — the socket itself is healthy.
          clearTimeout(state.rejoinTimer);
          state.rejoinTimer = setTimeout(function(){ sendJoin(c, state); }, backoff(state.joinAttempts++));
        }
      }
    };

    ws.onclose = function(evt){
      clearInterval(c.pingTimer);
      var alive = liveStates(c);
      var anyPatched = alive.some(function(state){ return state.patched; });
      alive.forEach(function(state){
        state.el.classList.add('rush-live-disconnected');
        clearTimeout(state.rejoinTimer); // a pending rejoin belonged to the dead socket
        state.resync = true;             // next render is a from-scratch re-mount; reset streams
        state.hookReplies = {};          // the dead socket's server will never answer these
        state.joined = false;            // this ref must rejoin before a pushEvent can go out live
      });
      if (c.navigating) return;
      // 4401: the server decided this connection's session is no longer valid (a password
      // change, "log out everywhere", an account disabled). Rejoining would re-mount every
      // view as an anonymous visitor *inside a page whose surrounding HTML was rendered for
      // the identity that just went away* — a nav bar still showing the account, next to
      // widgets that have silently gone empty. A reload re-fetches the whole page, which is
      // where the app's ordinary auth handling (a redirect to the login page, say) lives.
      // Through the same backoff as everything else, so revoking a user with many tabs open
      // doesn't fire them all at the same instant.
      if (evt && evt.code === 4401) {
        c.retryTimer = setTimeout(function(){ location.reload(); }, backoff(c.attempts++));
        return;
      }
      if (!alive.length) { conn = null; return; } // every ref dead or removed: stay down
      if (anyPatched) {
        // At least one still-alive ref's original join params are stale (it
        // patched since joining) -- a soft rejoin would silently reset it to
        // its pre-patch state. Reload instead, but through the SAME
        // backoff/jitter as a normal reconnect, so a mass-disconnect (a
        // redeploy, say) doesn't turn into a synchronized reload storm.
        c.retryTimer = setTimeout(function(){ location.reload(); }, backoff(c.attempts++));
        return;
      }
      c.retryTimer = setTimeout(function(){ connect(c); }, backoff(c.attempts++));
    };
  }

  // True if a reload is allowed now: at most one per 30s, tracked in sessionStorage
  // (unavailable storage means no reload, never a loop).
  function reloadOnce(){
    try {
      var last = +sessionStorage.getItem('rush-live-reload') || 0;
      if (Date.now() - last < 30000) return false;
      sessionStorage.setItem('rush-live-reload', String(Date.now()));
      return true;
    } catch (e) { return false; }
  }

  function sendJoin(c, state){
    if (state.dead || !c.ws || c.ws.readyState !== 1) return;
    var join = {t:'join', ref: state.ref, view: state.view, csrf: state.csrf};
    if (state.params !== null) join.params = state.params;
    if (state.paramsSig) join.params_sig = state.paramsSig;
    if (state.locale) join.locale = state.locale;
    c.ws.send(JSON.stringify(join));
    state.joined = true;
    // Flush any pushEvent frames a hook's mounted() queued before this ref had
    // ever joined (mounted() fires from mount() before the join is even sent —
    // see runHooks below). Same socket, sent right after the join frame, so the
    // server always sees join-then-event in order and never drops these as
    // "never joined".
    if (state.pendingHookPushes.length) {
      state.pendingHookPushes.forEach(function(frame){ c.ws.send(JSON.stringify(frame)); });
      state.pendingHookPushes = [];
    }
  }

  // ---- DOM events -> server (bound once per element; survive reconnects) ---

  function bindEvents(state){
    state.el.addEventListener('click', function(e){ relay(state, e, 'rush-click'); });
    state.el.addEventListener('input', function(e){ relay(state, e, 'rush-input'); });
    state.el.addEventListener('submit', function(e){
      var t = e.target.closest('[rush-submit]');
      if (!t || !state.el.contains(t)) return;
      e.preventDefault();
      scheduleOrFire(t, 'rush-submit', function(){
        var data = eventPayload(t);
        new FormData(t).forEach(function(v, k){ data[k] = v; });
        markLoading(state, t, 'rush-submit-loading');
        send(state, t.getAttribute('rush-submit'), data);
      });
    });
    // Keyboard: rush-keydown / rush-keyup, optionally filtered by rush-key="Escape"
    // (compared against KeyboardEvent.key). The payload carries the key pressed.
    state.el.addEventListener('keydown', function(e){ relayKey(state, e, 'rush-keydown'); });
    state.el.addEventListener('keyup', function(e){ relayKey(state, e, 'rush-keyup'); });
    // Focus events don't bubble — capture phase reaches them from the mount root.
    state.el.addEventListener('focus', function(e){ relay(state, e, 'rush-focus'); }, true);
    state.el.addEventListener('blur', function(e){ relay(state, e, 'rush-blur'); }, true);
    // Uploads: rush-upload="name" on <input type=file> (native file picker),
    // rush-drop-target="name" on a container (drag-and-drop onto it). Both feed
    // the same startUpload path — the slot name is the only thing that matters.
    state.el.addEventListener('change', function(e){
      var t = e.target.closest('[rush-upload]');
      if (!t || !state.el.contains(t) || !t.files || !t.files.length) return;
      startUpload(state, t.getAttribute('rush-upload'), t.files, t);
      t.value = ''; // allow re-selecting the same file (no 'change' fires on an unchanged value otherwise)
    });
    state.el.addEventListener('dragover', function(e){
      var t = e.target.closest('[rush-drop-target]');
      if (!t || !state.el.contains(t)) return;
      e.preventDefault(); // required for 'drop' to fire at all
      t.classList.add('rush-dragover');
    });
    state.el.addEventListener('dragleave', function(e){
      var t = e.target.closest('[rush-drop-target]');
      if (!t || !state.el.contains(t)) return;
      t.classList.remove('rush-dragover');
    });
    state.el.addEventListener('drop', function(e){
      var t = e.target.closest('[rush-drop-target]');
      if (!t || !state.el.contains(t)) return;
      e.preventDefault();
      t.classList.remove('rush-dragover');
      if (!e.dataTransfer || !e.dataTransfer.files.length) return;
      startUpload(state, t.getAttribute('rush-drop-target'), e.dataTransfer.files, t);
    });
  }

  function relayKey(state, e, attr){
    var t = e.target.closest('[' + attr + ']');
    if (!t || !state.el.contains(t)) return;
    var want = t.getAttribute('rush-key');
    if (want && want !== e.key) return;
    var payload = eventPayload(t);
    payload.key = e.key;
    scheduleOrFire(t, attr, function(){
      markLoading(state, t, attr + '-loading');
      send(state, t.getAttribute(attr), payload);
    });
  }

  function relay(state, e, attr){
    var t = e.target.closest('[' + attr + ']');
    if (!t || !state.el.contains(t)) return;
    scheduleOrFire(t, attr, function(){
      markLoading(state, t, attr + '-loading');
      send(state, t.getAttribute(attr), eventPayload(t));
    });
  }

  // rush-debounce="300" delays `fire` until `t` goes quiet for that long —
  // batches rapid-fire triggers (keystrokes, key-repeat) into one event.
  // rush-throttle="300" fires immediately, then drops every further trigger
  // on `t` until the window elapses (rate-limits double-clicks, held keys) —
  // unlike debounce, the FIRST trigger in a burst wins, not the last. At
  // most one applies; debounce wins if an element carries both (there's no
  // sensible way to combine "wait for quiet" with "fire immediately").
  // Gate state is keyed per `attr`, not just per element — an element can
  // carry two independent triggers (rush-keydown + rush-keyup, rush-focus +
  // rush-blur), and sharing one timer/cooldown between them would coalesce
  // or drop one event type in favor of the other.
  function scheduleOrFire(t, attr, fire){
    var debounceWait = parseInt(t.getAttribute('rush-debounce'), 10);
    if (debounceWait > 0) {
      var timers = t.__rushDebounce || (t.__rushDebounce = {});
      clearTimeout(timers[attr]);
      timers[attr] = setTimeout(fire, debounceWait);
      return;
    }
    var throttleWait = parseInt(t.getAttribute('rush-throttle'), 10);
    if (throttleWait > 0) {
      var until = t.__rushThrottleUntil || (t.__rushThrottleUntil = {});
      var now = Date.now();
      if (until[attr] && now < until[attr]) return; // within cooldown: drop
      until[attr] = now + throttleWait;
      fire();
      return;
    }
    fire();
  }

  // Mark `el` as awaiting a reply for this view — `cls` (e.g. "rush-click-loading")
  // is a CSS hook the built-in stylesheet gives a light opacity dim by default
  // (see LIVE_CLIENT_CSS); anything beyond that dim is on the app to style.
  // Cleared in one shot by clearLoading, since ordinary rush-* events carry no
  // per-call id to correlate a specific reply to a specific trigger (unlike a JS
  // hook's pushEvent) — the next frame for this ref is treated as "settled".
  //
  // But the server deliberately sends NO frame at all when an event produces an
  // identical render and no stream ops (an idempotent click, a keypress it
  // ignores) — "next frame" never arrives, so every entry also gets its own
  // timeout as a safety net: it self-clears (and unregisters from
  // pendingLoading) if no frame shows up in time, instead of sitting dimmed
  // forever and leaking into an ever-growing pendingLoading array.
  var LOADING_TIMEOUT = 10000;
  function markLoading(state, el, cls){
    el.classList.add(cls);
    var entry = {el: el, cls: cls};
    entry.timer = setTimeout(function(){
      var i = state.pendingLoading.indexOf(entry);
      if (i !== -1) state.pendingLoading.splice(i, 1);
      el.classList.remove(cls);
    }, LOADING_TIMEOUT);
    state.pendingLoading.push(entry);
  }

  function clearLoading(state){
    if (!state.pendingLoading.length) return;
    state.pendingLoading.forEach(function(p){ clearTimeout(p.timer); p.el.classList.remove(p.cls); });
    state.pendingLoading = [];
  }

  // rush-value-* attributes become payload fields (rush-value-id="42" -> {id:"42"}),
  // plus the live `value` for form controls — so a per-row button can say which row.
  function eventPayload(t){
    var payload = {};
    var names = t.getAttributeNames();
    for (var i = 0; i < names.length; i++) {
      if (names[i].indexOf('rush-value-') === 0) payload[names[i].slice(11)] = t.getAttribute(names[i]);
    }
    var tag = t.tagName;
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') payload.value = t.value;
    return payload;
  }

  function send(state, event, payload){
    var c = conn;
    if (state.dead || !c || !c.ws || c.ws.readyState !== 1) return; // disconnected: drop, the rejoin resyncs
    c.ws.send(JSON.stringify({t:'event', ref: state.ref, event: event, payload: payload}));
  }

  // ---- Uploads ----------------------------------------------------------
  // File bytes never ride the WebSocket — that channel carries small JSON
  // control frames only. Each file POSTs to /live/uploads (a plain multipart
  // route, `state.uploadSlots[name].ticket` proves which slot/config it's
  // for); the JSON response carries a signed completion ticket, relayed back
  // over THIS socket so the server can record the entry against the right
  // view. No live progress percentage in this version — `rush-uploading` is
  // just an in-flight/not marker for CSS to style (a spinner, a disabled
  // state), not a percentage.

  // A failed upload (too big, wrong type, over max_entries, a refusing or
  // unreachable server) used to be a console.error only. Now it is reported
  // three ways: the view gets a `rush:upload_error` event ({name, filename,
  // reason, status}; reason is too_large | not_accepted | too_many | network |
  // server | disconnected), the input/drop target gets a `rush-upload-error`
  // class and a bubbling, cancelable `rush:upload-error` CustomEvent, and —
  // unless a listener calls preventDefault() — a small alert message
  // right after it (ARIA alert role). The payload is client-asserted: treat it as a hint for the
  // UI, never as proof of anything.
  var UPLOAD_ERROR_TEXT = {
    too_large: 'is too large',
    not_accepted: 'is not an accepted file type',
    too_many: 'was not uploaded: too many files',
    network: 'could not be uploaded (network error)',
    server: 'could not be uploaded',
    disconnected: 'was uploaded, but the connection was lost'
  };

  function clearUploadError(el){
    if (!el) return;
    el.classList.remove('rush-upload-error');
    el._rushErrSlot = null;
    if (el._rushUploadMsg) {
      if (el._rushUploadMsg.parentNode) el._rushUploadMsg.parentNode.removeChild(el._rushUploadMsg);
      el._rushUploadMsg = null;
    }
  }

  function uploadFailed(state, name, file, reason, status, indicatorEl){
    console.error('[onrush-live] upload of "' + file.name + '" to "' + name + '" failed: ' + reason + (status ? ' (' + status + ')' : ''));
    var detail = {name: name, filename: file.name, reason: reason, status: status || null};
    send(state, 'rush:upload_error', detail);
    // The morph may have re-pointed the node at another slot while the upload was in
    // flight; the failure belongs to `name`, so it must not land on that other slot.
    if (!indicatorEl || slotOf(indicatorEl) !== name) return;
    indicatorEl.classList.add('rush-upload-error');
    indicatorEl._rushErrSlot = name; // the class belongs to this slot, not to the node
    var ev = new CustomEvent('rush:upload-error', {bubbles: true, cancelable: true, detail: detail});
    if (!indicatorEl.dispatchEvent(ev)) return; // a listener took over the message
    if (indicatorEl._rushUploadMsg && indicatorEl._rushUploadMsg.parentNode) {
      indicatorEl._rushUploadMsg.parentNode.removeChild(indicatorEl._rushUploadMsg);
    }
    // Inside a rush-stream container the children are op-owned (stream code counts
    // them, the limit evicts them, renders never sweep them), so no default message
    // goes there: the class, the DOM event and the view event still report it.
    if (insideStream(indicatorEl)) return;
    var msg = document.createElement('span');
    msg.className = 'rush-upload-message';
    msg.setAttribute('rush-client-only', '');
    msg.setAttribute('role', 'alert');
    msg.textContent = '"' + file.name + '" ' + (UPLOAD_ERROR_TEXT[reason] || UPLOAD_ERROR_TEXT.server);
    if (indicatorEl.parentNode) indicatorEl.parentNode.insertBefore(msg, indicatorEl.nextSibling);
    msg._rushOwner = indicatorEl;
    msg._rushSlot = indicatorEl._rushErrSlot;
    indicatorEl._rushUploadMsg = msg;
  }

  // An upload starting for a slot supersedes every earlier failure of that slot,
  // whichever target (input or drop zone) it was reported on.
  function clearSlotErrors(state, name, indicatorEl){
    clearUploadError(indicatorEl);
    if (!state.el || !state.el.querySelectorAll) return;
    var nodes = state.el.querySelectorAll('[rush-upload],[rush-drop-target]');
    for (var i = 0; i < nodes.length; i++) {
      if (slotOf(nodes[i]) === name) clearUploadError(nodes[i]);
    }
  }

  function startUpload(state, name, fileList, indicatorEl){
    clearSlotErrors(state, name, indicatorEl);
    var slot = state.uploadSlots[name];
    if (!slot) {
      console.error('[onrush-live] no upload slot "' + name + '" (allow_upload not called, or its ticket has not arrived yet)');
      return;
    }
    var files = Array.prototype.slice.call(fileList);
    if (slot.maxEntries && files.length > slot.maxEntries) {
      files.slice(slot.maxEntries).forEach(function(file){ uploadFailed(state, name, file, 'too_many', 0, indicatorEl); });
      files = files.slice(0, slot.maxEntries);
    }
    files.forEach(function(file){ uploadFile(state, name, slot, file, indicatorEl); });
  }

  // Client-side pre-check only (UX: skip a doomed request) — the server
  // re-derives this exact slot's config from the signed ticket and enforces
  // it for real; a tampered accept/maxSize here changes nothing server-side.
  function acceptOk(accept, file){
    if (!accept || !accept.length) return true;
    return accept.some(function(pattern){
      if (pattern.slice(-2) === '/*') return file.type.indexOf(pattern.slice(0, -1)) === 0;
      if (pattern.charAt(0) === '.') return file.name.toLowerCase().slice(-pattern.length) === pattern.toLowerCase();
      return file.type === pattern;
    });
  }

  function uploadFile(state, name, slot, file, indicatorEl){
    if (slot.maxSize && file.size > slot.maxSize) {
      uploadFailed(state, name, file, 'too_large', 0, indicatorEl);
      return;
    }
    if (!acceptOk(slot.accept, file)) {
      uploadFailed(state, name, file, 'not_accepted', 0, indicatorEl);
      return;
    }
    var entryRef = 'u' + (++state.uploadRefSeq);
    var body = new FormData();
    body.append('ticket', slot.ticket);
    body.append('entry_ref', entryRef);
    body.append('file', file, file.name);
    if (indicatorEl) indicatorEl.classList.add('rush-uploading');
    fetch('/live/uploads', {method: 'POST', body: body}).then(function(res){
      if (!res.ok) {
        var e = new Error('upload failed with status ' + res.status);
        e.uploadStatus = res.status;
        throw e;
      }
      return res.json();
    }).then(function(data){
      if (indicatorEl) indicatorEl.classList.remove('rush-uploading');
      var c = conn;
      if (state.dead || !c || !c.ws || c.ws.readyState !== 1) { // disconnected: the entry is stored, but this attempt can't report it
        uploadFailed(state, name, file, 'disconnected', 0, indicatorEl);
        return;
      }
      c.ws.send(JSON.stringify({t:'uploadcomplete', ref: state.ref, name: name, ticket: data.ticket}));
    }).catch(function(err){
      if (indicatorEl) indicatorEl.classList.remove('rush-uploading');
      var status = err && err.uploadStatus;
      var reason = !status ? 'network' : status === 413 ? 'too_large' : status === 415 ? 'not_accepted' : status === 429 ? 'too_many' : 'server';
      uploadFailed(state, name, file, reason, status, indicatorEl);
    });
  }

  // ---- DOM morphing ---------------------------------------------------------
  // A small attribute-preserving morph instead of innerHTML replacement, so
  // unchanged nodes — including the focused input, its value, and its cursor —
  // survive re-renders. Elements are matched by id when present, else by position
  // and tag.

  function morph(el, html, preserveAllFormState){
    var tpl = document.createElement('template');
    tpl.innerHTML = html;
    morphChildren(el, tpl.content, preserveAllFormState);
  }

  // ---- Streams --------------------------------------------------------------
  // A `rush-stream` container's children are owned by these ops, not by full
  // renders (morphNode skips them). Items are keyed by their DOM id, so an
  // insert of an existing id updates in place; rush-stream-limit="N" caps the
  // list, trimming the end opposite the insert.

  function streamItem(html){
    var tpl = document.createElement('template');
    tpl.innerHTML = html;
    return tpl.content.firstElementChild;
  }

  // Scoped, CSS.escape-free id lookup (ids may contain characters a bare
  // `#id` selector chokes on).
  function childById(container, id){
    var kids = container.children;
    for (var i = 0; i < kids.length; i++) if (kids[i].id === id) return kids[i];
    return null;
  }

  function applyStream(state, ops){
    if (!ops) return;
    for (var i = 0; i < ops.length; i++) {
      var op = ops[i];
      var container = childInclusive(state.el, op.container);
      if (!container) continue;
      if (op.op === 'reset') {
        while (container.firstChild) { destroyHooks(container.firstChild); container.removeChild(container.firstChild); }
      } else if (op.op === 'delete') {
        var gone = childById(container, op.id);
        if (gone) { destroyHooks(gone); container.removeChild(gone); }
      } else if (op.op === 'insert') {
        var node = streamItem(op.html);
        if (!node) continue;
        var existing = childById(container, op.id);
        if (existing) {
          morphNode(existing, node);           // update in place, keep DOM identity
          runHooks(state, existing);
        } else {
          if (op.at === 'start') container.insertBefore(node, container.firstChild);
          else container.appendChild(node);
          runHooks(state, node);
          enforceLimit(container, op.at);
        }
      }
    }
  }

  function enforceLimit(container, at){
    var lim = parseInt(container.getAttribute('rush-stream-limit'), 10);
    if (!(lim > 0)) return;
    while (container.children.length > lim) {
      var drop = at === 'start' ? container.lastElementChild : container.firstElementChild;
      if (!drop) break;
      destroyHooks(drop); container.removeChild(drop);
    }
  }

  // The stream container may be the mount root itself or a descendant.
  function childInclusive(root, id){
    if (root.id === id) return root;
    var kids = root.querySelectorAll('[id]');
    for (var i = 0; i < kids.length; i++) if (kids[i].id === id) return kids[i];
    return null;
  }

  // Empty every rush-stream container under `root` (used on reconnect, before the
  // resync render, so a re-mounted view's re-seed doesn't collide with stale items).
  function resetStreams(root){
    var containers = root.querySelectorAll('[rush-stream]');
    for (var i = 0; i < containers.length; i++) {
      var c = containers[i];
      while (c.firstChild) { destroyHooks(c.firstChild); c.removeChild(c.firstChild); }
    }
  }

  // Is `el` inside (not equal to) a rush-stream container? Its children are
  // op-owned, so a full render's hook pass must not fire their lifecycle.
  function insideStream(el){
    var p = el.parentElement;
    while (p) { if (p.hasAttribute('rush-stream')) return true; p = p.parentElement; }
    return false;
  }

  function compatible(a, b){
    if (a.nodeType !== b.nodeType) return false;
    if (a.nodeType !== 1) return true; // text/comment morph by value
    return a.tagName === b.tagName && (a.id || '') === (b.id || '');
  }

  function morphChildren(from, to, preserveAllFormState){
    var byId = {}, c;
    for (c = from.firstChild; c; c = c.nextSibling) {
      if (c.nodeType === 1 && c.id) byId[c.id] = c;
    }
    var cursor = skipClientOnly(from.firstChild); // walks the existing children in order
    var want = to.firstChild;
    while (want) {
      var next = want.nextSibling;
      var match = null;
      if (want.nodeType === 1 && want.id && byId[want.id]) match = byId[want.id]; // keyed
      else if (cursor && compatible(cursor, want)) match = cursor;                // positional
      if (match) {
        if (match === cursor) cursor = skipClientOnly(cursor.nextSibling);
        else from.insertBefore(match, cursor); // keyed node moved into place
        morphNode(match, want, preserveAllFormState);
      } else {
        from.insertBefore(want, cursor);       // brand new node, adopted as-is
      }
      want = next;
    }
    while (cursor) { var gone = cursor; cursor = skipClientOnly(cursor.nextSibling); destroyHooks(gone); from.removeChild(gone); }
    sweepClientOnly(from);
  }

  function isUploadTarget(el){
    return el.hasAttribute('rush-upload') || el.hasAttribute('rush-drop-target');
  }

  // The upload slot name an element feeds (null when it is not an upload target).
  function slotOf(el){
    return el.getAttribute('rush-upload') || el.getAttribute('rush-drop-target');
  }

  // Drop client-inserted upload messages whose owner is gone, moved, or is no
  // longer an upload target after this render (the morph never removes them
  // itself, so without this a stale alert would outlive its input).
  function sweepClientOnly(parent){
    var c = parent.firstChild;
    while (c) {
      var next = c.nextSibling;
      if (c.nodeType === 1 && c.hasAttribute('rush-client-only')) {
        var o = c._rushOwner;
        if (!o || o.parentNode !== parent || c.previousSibling !== o || !isUploadTarget(o) || slotOf(o) !== c._rushSlot) {
          if (o && o._rushUploadMsg === c) { o._rushUploadMsg = null; if (o._rushErrSlot !== slotOf(o)) o._rushErrSlot = null; }
          parent.removeChild(c);
        }
      }
      c = next;
    }
  }

  // Nodes the client itself inserted (the default upload-error message) carry
  // rush-client-only: the morph neither matches, adopts nor removes them, so they
  // never shift the positional matching of the view's own children.
  function skipClientOnly(n){
    while (n && n.nodeType === 1 && n.hasAttribute('rush-client-only')) n = n.nextSibling;
    return n;
  }

  function morphNode(from, to, preserveAllFormState){
    if (to.nodeType === 3 || to.nodeType === 8) { // text / comment
      if (from.nodeValue !== to.nodeValue) from.nodeValue = to.nodeValue;
      return;
    }
    if (to.nodeType !== 1) return;
    morphAttrs(from, to);
    // A stream container's children belong to stream ops, not to full renders:
    // morph its attributes but leave its children untouched.
    if (from.hasAttribute('rush-stream')) return;
    morphChildren(from, to, preserveAllFormState);
    syncFormState(from, to, preserveAllFormState);
  }

  function morphAttrs(from, to){
    // rush-upload-error is client-owned state: the server HTML never carries it,
    // so keep it across renders while the element is still an upload target.
    var keepErr = from.classList && from.classList.contains('rush-upload-error') && isUploadTarget(to) &&
      from._rushErrSlot === slotOf(to); // a reused node now feeding another slot drops the error
    if (!keepErr) from._rushErrSlot = null;
    var i, names = to.getAttributeNames();
    for (i = 0; i < names.length; i++) {
      var v = to.getAttribute(names[i]);
      if (from.getAttribute(names[i]) !== v) from.setAttribute(names[i], v);
    }
    names = from.getAttributeNames();
    for (i = 0; i < names.length; i++) {
      if (!to.hasAttribute(names[i])) from.removeAttribute(names[i]);
    }
    if (keepErr) from.classList.add('rush-upload-error');
  }

  // Bring a form control's *live* state in line with the server render — unless the
  // user is typing in it right now (focused), in which case their value and cursor
  // win; or this is a reconnect's resync render (preserveAllFormState), in which
  // case EVERY control's live value wins — the fresh mount never saw any of it.
  function syncFormState(from, to, preserveAllFormState){
    var tag = from.tagName;
    if (tag !== 'INPUT' && tag !== 'TEXTAREA' && tag !== 'SELECT') return;
    if (preserveAllFormState || from === document.activeElement) return;
    if (tag === 'INPUT') {
      if (to.hasAttribute('value') && from.value !== to.getAttribute('value')) from.value = to.getAttribute('value');
      if (from.type === 'checkbox' || from.type === 'radio') from.checked = to.hasAttribute('checked');
    } else if (tag === 'TEXTAREA') {
      if (from.value !== to.textContent) from.value = to.textContent;
    } else {
      for (var i = 0; i < from.options.length; i++) from.options[i].selected = from.options[i].hasAttribute('selected');
    }
  }

  // ---- JS hooks (window.onrushHooks) ----------------------------------------
  // <div rush-hook="Chart"> pairs with a registered lifecycle object:
  //   window.onrushHooks = { Chart: { mounted(el){}, updated(el){}, destroyed(el){} } };
  // `mounted` fires once per element (the morph *preserves* matched nodes, so a
  // re-render doesn't re-mount — that's the whole point); `updated` fires after
  // every server render; `destroyed` when the morph removes the element. Every
  // callback runs with `this` bound to a per-element context exposing
  // `this.el` (same value as the `el` argument), `this.pushEvent(event, payload,
  // callback)` (hook -> server, replied to via Socket::reply), and
  // `this.handleEvent(event, callback)` (server -> hook, via Socket::push_event)
  // — the escape hatch's interop channel, not just the lifecycle shell.

  // `skipStreams` (set for the post-render pass) leaves stream items' hooks alone —
  // they're op-owned, so applyStream fires their mounted/updated, not the render.
  function runHooks(state, root, skipStreams){
    if (root.nodeType !== 1) return;
    var apply = function(el){ if (!(skipStreams && insideStream(el))) hookOn(state, el); };
    if (root.hasAttribute('rush-hook')) apply(root);
    root.querySelectorAll('[rush-hook]').forEach(apply);
  }

  function hookOn(state, el){
    var reg = window.onrushHooks || {};
    var hook = reg[el.getAttribute('rush-hook')];
    if (!hook) return;
    if (!el.__rushHooked) {
      el.__rushHooked = true;
      var ctx = makeHookContext(state, el);
      el.__rushHookCtx = ctx;
      if (hook.mounted) hook.mounted.call(ctx, el);
      return;
    }
    if (hook.updated) hook.updated.call(el.__rushHookCtx, el);
  }

  function destroyHooks(node){
    if (node.nodeType !== 1) return;
    var reg = window.onrushHooks || {};
    var fire = function(el){
      var hook = reg[el.getAttribute('rush-hook')];
      var ctx = el.__rushHookCtx;
      if (el.__rushHooked && hook && hook.destroyed) hook.destroyed.call(ctx, el);
      // Drop this element's handleEvent registrations too, or a removed hook's
      // callback keeps firing (closing over a detached el) on every future
      // pushevent for that event name — a leak `mounted`/`destroyed` alone
      // wouldn't catch since state.hookListeners lives on the shared view state,
      // not on the element.
      if (ctx && ctx.__offHookListeners) ctx.__offHookListeners();
      delete el.__rushHookCtx;
    };
    if (node.hasAttribute('rush-hook')) fire(node);
    node.querySelectorAll('[rush-hook]').forEach(fire);
  }

  // Per-hook-element interop object: `this` inside mounted/updated/destroyed.
  function makeHookContext(state, el){
    var registered = []; // {event, callback} pairs this element added, for cleanup
    return {
      el: el,
      pushEvent: function(event, payload, callback){ pushHookEvent(state, event, payload, callback); },
      handleEvent: function(event, callback){
        onHookEvent(state, event, callback);
        registered.push({event: event, callback: callback});
      },
      __offHookListeners: function(){
        registered.forEach(function(r){ offHookEvent(state, r.event, r.callback); });
        registered.length = 0;
      }
    };
  }

  // Hook -> server: rides the same {t:'event'} frame a rush-click does, tagged
  // with a per-view hook_ref so the server's Outgoing::Reply (if the handler
  // calls Socket::reply) routes back to `callback` and nowhere else.
  function pushHookEvent(state, event, payload, callback){
    if (state.dead) return; // permanently stopped: nowhere to ever send this
    var frame = {t:'event', ref: state.ref, event: event, payload: payload || {}};
    if (callback) {
      frame.hook_ref = 'h' + (++state.hookRefSeq);
      state.hookReplies[frame.hook_ref] = callback;
    }
    var c = conn;
    if (state.joined && c && c.ws && c.ws.readyState === 1) {
      c.ws.send(JSON.stringify(frame));
    } else {
      // mounted() runs before this ref's join is even sent (see mount()), so a
      // hook that pushes an event on mount would otherwise have its frame
      // silently dropped by a socket that isn't open yet — buffer it instead;
      // sendJoin flushes this right after the join frame reaches the wire.
      state.pendingHookPushes.push(frame);
    }
  }

  // Server -> hook: register `callback` for the next Outgoing::PushEvent frames
  // this view receives naming `event` (Socket::push_event on the server).
  function onHookEvent(state, event, callback){
    (state.hookListeners[event] = state.hookListeners[event] || []).push(callback);
  }

  // Unregister one `handleEvent` callback — called when the hook's element is
  // destroyed, so a removed widget's listener stops firing.
  function offHookEvent(state, event, callback){
    var arr = state.hookListeners[event];
    if (!arr) return;
    var i = arr.indexOf(callback);
    if (i !== -1) arr.splice(i, 1);
  }

  // ---- Boot + dynamically inserted mounts (htmx swaps, JS inserts) ----------

  function boot(){
    mountAll(document);
    // A MutationObserver keeps late arrivals live: any [data-rush-live] element
    // inserted after page load (htmx swap, fetch+insertAdjacentHTML, …) joins the
    // shared socket, and removed mounts send a leave for their ref.
    new MutationObserver(function(muts){
      for (var i = 0; i < muts.length; i++) {
        var j, n;
        for (j = 0; j < muts[i].addedNodes.length; j++) {
          n = muts[i].addedNodes[j];
          if (n.nodeType !== 1) continue;
          if (n.hasAttribute('data-rush-live')) mount(n);
          mountAll(n);
        }
        for (j = 0; j < muts[i].removedNodes.length; j++) {
          n = muts[i].removedNodes[j];
          if (n.nodeType !== 1 || document.documentElement.contains(n)) continue; // moved, not removed
          if (n.__rushLive) teardown(n.__rushLive);
          n.querySelectorAll('[data-rush-live]').forEach(function(el){
            if (el.__rushLive) teardown(el.__rushLive);
          });
        }
      }
    }).observe(document.documentElement, {childList: true, subtree: true});
  }
  if (document.readyState !== 'loading') boot();
  else document.addEventListener('DOMContentLoaded', boot);

  // Back/forward always does a real page load — there's no way to reconstruct
  // patched view state from history alone; only forward-progress via
  // push_patch/replace_patch avoids a full reload.
  window.addEventListener('popstate', function(){ location.reload(); });

  // Public hooks: window.onrushLive.mountAll() re-scans the page (or a subtree).
  window.onrushLive = { mountAll: mountAll, mount: mount };
})();
