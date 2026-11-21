// Hides done/canceled cards once they have been on screen; state lives only in localStorage.
(function () {
  "use strict";

  var SEEN_KEY = "sr.ui.seenClosed.v1";
  var SHOW_KEY = "sr.ui.showClosed.v1";

  function openStorage() {
    try {
      var s = window.localStorage;
      s.setItem("sr.ui.probe", "1");
      s.removeItem("sr.ui.probe");
      return s;
    } catch (e) {
      return null;
    }
  }

  function readSeen(store) {
    if (!store) return [];
    try {
      var v = JSON.parse(store.getItem(SEEN_KEY) || "[]");
      return Array.isArray(v) ? v.filter(function (k) { return typeof k === "string"; }) : [];
    } catch (e) {
      return [];
    }
  }

  function readShow(store) {
    if (!store) return false;
    try {
      return store.getItem(SHOW_KEY) === "1";
    } catch (e) {
      return false;
    }
  }

  function write(store, key, value) {
    if (!store) return;
    try {
      store.setItem(key, value);
    } catch (e) {
      // Quota or a revoked permission: keep going with in-page state.
    }
  }

  // Pure: which closed keys to hide, and what the seen list becomes once this render is on screen.
  function plan(closedKeys, seenBefore, showClosed) {
    var seen = {};
    seenBefore.forEach(function (k) { seen[k] = true; });
    var hideable = closedKeys.filter(function (k) { return seen[k]; });
    return {
      hideable: hideable,
      hidden: showClosed ? [] : hideable,
      // Dropping keys no longer closed keeps storage bounded and forgets reopened tasks.
      seenAfter: closedKeys.slice()
    };
  }

  if (typeof document === "undefined") {
    if (typeof module === "object") module.exports = { plan: plan };
    return;
  }

  var root = document.documentElement;
  root.classList.add("sr-pending");

  function start() {
    try {
      run();
    } finally {
      root.classList.remove("sr-pending");
    }
  }

  function run() {
    var store = openStorage();
    var cards = Array.prototype.slice.call(document.querySelectorAll(".card[data-closed]"));
    var closedKeys = cards.map(function (c) { return c.getAttribute("data-closed"); });
    var seenBefore = readSeen(store);
    var show = readShow(store);
    var toggle = document.getElementById("closed-toggle");

    function apply() {
      var p = plan(closedKeys, seenBefore, show);
      var hide = {};
      p.hidden.forEach(function (k) { hide[k] = true; });
      cards.forEach(function (c) { c.hidden = !!hide[c.getAttribute("data-closed")]; });
      Array.prototype.forEach.call(document.querySelectorAll(".lane"), function (lane) {
        var all = lane.querySelectorAll(".card");
        var visible = Array.prototype.filter.call(all, function (c) { return !c.hidden; });
        var count = lane.querySelector(".count");
        if (count) count.textContent = String(visible.length);
        lane.hidden = all.length > 0 && visible.length === 0;
      });
      if (toggle) {
        toggle.textContent = "Show closed (" + p.hideable.length + ")";
        toggle.setAttribute("aria-pressed", show ? "true" : "false");
        toggle.hidden = false;
      }
    }

    function markSeen() {
      write(store, SEEN_KEY, JSON.stringify(plan(closedKeys, seenBefore, show).seenAfter));
    }

    if (toggle) {
      toggle.addEventListener("click", function () {
        show = !show;
        write(store, SHOW_KEY, show ? "1" : "0");
        apply();
      });
    }
    apply();

    if (document.visibilityState === "visible") {
      markSeen();
    } else {
      document.addEventListener("visibilitychange", function onVisible() {
        if (document.visibilityState !== "visible") return;
        document.removeEventListener("visibilitychange", onVisible);
        markSeen();
      });
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", start);
  } else {
    start();
  }
})();
