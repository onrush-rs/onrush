(function(){
  var region = document.getElementById('rush-live-region');
  if (!region || region.__rushLive) return;
  region.__rushLive = true;
  // One stream for each document. A region that htmx swapped in (a boosted link) replaces the
  // stream of the region that it removed.
  if (window.__rushLiveSource) window.__rushLiveSource.close();
  var url = region.getAttribute('data-rush-live-url');
  var gone = region.getAttribute('data-rush-live-gone');
  var busy = false, again = false, source = null;
  // A region that is not in the document now does nothing, and closes its stream.
  function detached(){
    if (region.isConnected) return false;
    if (source) source.close();
    return true;
  }
  function typing(){
    var a = document.activeElement;
    return !!a && region.contains(a) && /^(INPUT|TEXTAREA|SELECT)$/.test(a.tagName);
  }
  function refresh(){
    if (detached()) return;
    if (busy || typing()) { again = true; return; }
    again = false;
    busy = true;
    fetch(location.href, {credentials: 'same-origin', headers: {Accept: 'text/html'}})
      .then(function(r){ if (!r.ok) throw new Error(r.status); return r.text(); })
      .then(function(text){
        if (detached()) return;
        var fresh = new DOMParser().parseFromString(text, 'text/html').getElementById('rush-live-region');
        if (!fresh) return;
        var checked = {};
        region.querySelectorAll('input[type=checkbox]:checked').forEach(function(c){ checked[c.name + '=' + c.value] = true; });
        region.innerHTML = fresh.innerHTML;
        region.querySelectorAll('input[type=checkbox]').forEach(function(c){ if (checked[c.name + '=' + c.value]) c.checked = true; });
        // htmx does not watch the DOM: new `hx-*` markup in the region needs `process`.
        if (window.htmx && typeof window.htmx.process === 'function') window.htmx.process(region);
      })
      .catch(function(){})
      .then(function(){ busy = false; if (again) setTimeout(refresh, 250); });
  }
  function open(){
    source = new EventSource(url);
    window.__rushLiveSource = source;
    source.addEventListener('refresh', refresh);
    source.addEventListener('gone', function(){
      source.close();
      if (!detached() && gone) location.assign(gone);
    });
  }
  region.addEventListener('focusout', function(){ if (again) setTimeout(refresh, 0); });
  window.addEventListener('pagehide', function(){ if (source) source.close(); });
  // A page restored from the back-forward cache opens its stream again. The digest in `url` is
  // the digest of the first paint, so an old page gets `refresh` at once.
  window.addEventListener('pageshow', function(e){ if (e.persisted && !detached()) open(); });
  open();
})();
