(function () {
  var root = document.documentElement;
  var toggle = document.querySelector("[data-theme-toggle]");
  var systemTheme = matchMedia("(prefers-color-scheme: dark)");
  var themeColors = document.querySelectorAll('meta[name="theme-color"]');
  function current() {
    return root.dataset.theme || (systemTheme.matches ? "dark" : "light");
  }
  function updateTheme() {
    var next = current() === "dark" ? "light" : "dark";
    toggle.setAttribute("aria-label", "Switch to " + next + " theme");
    toggle.querySelector(".theme-toggle__label").textContent = next === "dark" ? "Dark" : "Light";
    themeColors.forEach(function (meta, index) {
      var theme = index === 0 ? "light" : "dark";
      meta.media = root.dataset.theme
        ? (current() === theme ? "all" : "not all")
        : "(prefers-color-scheme: " + theme + ")";
    });
  }
  toggle.addEventListener("click", function () {
    root.dataset.theme = current() === "dark" ? "light" : "dark";
    try { localStorage.setItem("xcom-theme", root.dataset.theme); } catch (e) {}
    updateTheme();
  });
  systemTheme.addEventListener("change", updateTheme);
  updateTheme();
  toggle.hidden = false;

  var copy = document.querySelector("[data-copy]");
  var source = document.querySelector(copy.dataset.copy);
  var status = document.querySelector("[data-copy-status]");
  copy.addEventListener("click", async function () {
    try {
      await navigator.clipboard.writeText(source.textContent);
      status.textContent = "Copied the install command.";
    } catch (e) {
      var range = document.createRange();
      range.selectNodeContents(source);
      var selection = getSelection();
      selection.removeAllRanges();
      selection.addRange(range);
      status.textContent = "Copy failed. The command is selected. Press Ctrl+C or Command+C to copy it.";
    }
  });
  copy.hidden = false;

  // The one authored motion: each frame's line draws once when the frame scrolls into view.
  var frames = document.querySelectorAll("[data-draw]");
  var still = matchMedia("(prefers-reduced-motion: reduce)").matches;
  if (frames.length && !still && "IntersectionObserver" in window) {
    var seen = new IntersectionObserver(function (entries) {
      entries.forEach(function (entry) {
        if (!entry.isIntersecting) return;
        var frame = entry.target;
        requestAnimationFrame(function () { frame.dataset.draw = "run"; });
        seen.unobserve(frame);
      });
    }, { threshold: 0.4 });
    frames.forEach(function (frame) { frame.dataset.draw = "armed"; seen.observe(frame); });
  }
})();
