// Docs search: every page whose title or text contains all the typed words.
(function () {
  var input = document.getElementById("site-search-input");
  var list = document.getElementById("site-search-results");
  if (!input || !list) return;

  var pages = null;
  var loading = null;

  // The index is about 1.5 MB, so it is fetched on first use and not on page load.
  function load() {
    if (!loading) {
      loading = fetch(input.dataset.index)
        .then(function (r) { return r.json(); })
        .then(function (docs) {
          pages = docs.map(function (d) {
            return { url: d.url, title: d.title || d.url, body: d.body || "", text: ((d.title || "") + "\n" + (d.body || "")).toLowerCase() };
          });
        });
    }
    return loading;
  }

  function snippet(page, word) {
    var at = page.body.toLowerCase().indexOf(word);
    if (at < 0) return "";
    var start = Math.max(0, at - 40);
    return (start > 0 ? "\u2026" : "") + page.body.slice(start, at + 80).replace(/\s+/g, " ") + "\u2026";
  }

  function render() {
    var words = input.value.toLowerCase().split(/\s+/).filter(Boolean);
    list.textContent = "";
    if (!words.length || !pages) { list.hidden = true; return; }

    var hits = pages.filter(function (p) {
      return words.every(function (w) { return p.text.indexOf(w) >= 0; });
    });
    // A page that names the words in its title is the better answer.
    hits.sort(function (a, b) {
      var at = words.every(function (w) { return a.title.toLowerCase().indexOf(w) >= 0; });
      var bt = words.every(function (w) { return b.title.toLowerCase().indexOf(w) >= 0; });
      // The index order changes from build to build, so ties sort by title.
      return (bt ? 1 : 0) - (at ? 1 : 0) || a.title.localeCompare(b.title);
    });

    hits.slice(0, 20).forEach(function (p) {
      var li = document.createElement("li");
      var a = document.createElement("a");
      a.href = p.url;
      var title = document.createElement("strong");
      title.textContent = p.title;
      var text = document.createElement("span");
      text.textContent = snippet(p, words[0]);
      a.appendChild(title);
      a.appendChild(text);
      li.appendChild(a);
      list.appendChild(li);
    });
    if (!hits.length) {
      var none = document.createElement("li");
      none.className = "site-search-empty";
      none.textContent = "No pages match.";
      list.appendChild(none);
    }
    list.hidden = false;
  }

  input.addEventListener("focus", function () { load().then(render); });
  input.addEventListener("input", function () { load().then(render); });
  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape") { list.hidden = true; input.blur(); }
    var typing = /^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement.tagName);
    if (e.key === "/" && !typing) { e.preventDefault(); input.focus(); }
  });
  document.addEventListener("click", function (e) {
    if (!e.target.closest(".site-search")) list.hidden = true;
  });
})();
