
(function(){
  if (window.__rushDevReload) return; // one connection per page
  window.__rushDevReload = true;
  var source = new EventSource('/__rush/dev/reload');
  source.addEventListener('reload', function(){ location.reload(); });
})();
