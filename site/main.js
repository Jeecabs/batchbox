const demo = document.querySelector("dialog");
const film = demo.querySelector("video");

document.querySelector(".watch").addEventListener("click", event => {
  if (!demo.showModal || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  event.preventDefault();
  demo.showModal();
  film.play().catch(() => {
    // Keep the controls available if the browser requires another tap.
    if (film.error) window.location.assign(film.src);
  });
});
demo.addEventListener("click", event => {
  if (event.target === demo) demo.close();
});
demo.addEventListener("close", () => {
  film.pause();
  film.currentTime = 0;
});

// All four files come from the same Pages build. Searches run in the browser.
const needle = document.querySelector("#needle");
const results = document.querySelector(".matches");
const sources = document.querySelectorAll(".sources li");
const presets = document.querySelector(".presets");
const error = document.querySelector("#search-error");
const formatter = new Intl.NumberFormat("en-GB");
const encoder = new TextEncoder();

async function readSource(row) {
  const path = row.querySelector("span").textContent;
  const response = await fetch(path);
  if (!response.ok) throw new Error("Could not load " + path);
  const source = await response.text();
  const lines = source.split("\n");
  if (lines.at(-1) === "") lines.pop();
  return { row, path, lines, bytes: encoder.encode(source).length };
}

function renderMatch({ path, number, text, query }) {
  const match = document.createElement("div");
  const link = document.createElement("a");
  link.href = "https://github.com/Jeecabs/batchbox/blob/main/" + path + "#L" + number;
  link.textContent = path + ":" + number;
  const code = document.createElement("code");
  const index = text.indexOf(query);
  if (index === -1 || !query) {
    code.textContent = text;
  } else {
    const highlight = document.createElement("mark");
    highlight.textContent = query;
    code.append(text.slice(0, index), highlight, text.slice(index + query.length));
  }
  match.append(link, code);
  return match;
}

function setUpSearch(files) {
  const totalLines = files.reduce((sum, file) => sum + file.lines.length, 0);
  const totalBytes = files.reduce((sum, file) => sum + file.bytes, 0);
  document.querySelector("#read-count").textContent = formatter.format(totalLines);
  for (const { row, lines } of files) {
    row.querySelector("small").textContent = formatter.format(lines.length) + " lines";
  }
  const scan = document.querySelector(".scan");
  const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
  const browse = document.querySelector(".browse");
  const sentBytes = document.querySelector("#sent-bytes");
  const position = document.querySelector("#position");
  const comparison = document.querySelector("#comparison");
  let matches = [];
  let current = 0;

  function showMatch(index) {
    if (!matches.length) {
      const empty = document.createElement("div");
      empty.textContent = "No matches. Try a different search.";
      results.replaceChildren(empty);
      return;
    }
    current = (index + matches.length) % matches.length;
    position.textContent = (current + 1) + "/" + matches.length;
    results.replaceChildren(renderMatch(matches.at(current)));
    results.scrollTop = 0;
  }

  document.querySelector("#previous").addEventListener("click", () => showMatch(current - 1));
  document.querySelector("#next").addEventListener("click", () => showMatch(current + 1));
  browse.addEventListener("keydown", event => {
    switch (event.key) {
      case "ArrowLeft": showMatch(current - 1); break;
      case "ArrowRight": showMatch(current + 1); break;
      case "Home": showMatch(0); break;
      case "End": showMatch(matches.length - 1); break;
      default: return;
    }
    event.preventDefault();
  });

  function search() {
    const query = needle.value;
    matches = [];
    for (const { row, path, lines } of files) {
      const start = matches.length;
      lines.forEach((line, index) => {
        if (!line.includes(query)) return;
        matches.push({ path, number: index + 1, text: line.trim(), query });
      });
      row.classList.toggle("hit", matches.length > start);
    }

    const output = matches.map(({ path, number, text }) => path + ":" + number + ": " + text).join("\n");
    const size = encoder.encode(output).length;
    const bytes = formatter.format(size);
    const difference = Math.abs(100 * (size - totalBytes) / totalBytes).toFixed(2);
    comparison.textContent = size === totalBytes ? "" : "(" + difference + "% " + (size < totalBytes ? "smaller" : "larger") + ")";
    const count = formatter.format(matches.length);
    document.querySelector("#script mark").textContent = JSON.stringify(query);
    document.querySelector("#sent-count").textContent = count + (matches.length === 1 ? " line back." : " lines back.");
    document.querySelector("#volume").replaceChildren(formatter.format(totalBytes) + " bytes → " + bytes + " bytes ", comparison);
    sentBytes.textContent = bytes + " bytes";
    sentBytes.hidden = matches.length > 1;
    browse.hidden = matches.length <= 1;
    showMatch(0);
  }

  function runSignal() {
    if (reducedMotion.matches) return;
    for (const animation of scan.getAnimations()) animation.cancel();
    scan.animate([
      { clipPath: "inset(0 100% 0 0) fill-box" },
      { clipPath: "inset(0 70% 0 0) fill-box", offset: .23 },
      { clipPath: "inset(0 0 0 70%) fill-box", offset: .77 },
      { clipPath: "inset(0 0 0 100%) fill-box" },
    ], { duration: 700, easing: "linear" });
  }

  needle.disabled = false;
  presets.hidden = false;
  needle.addEventListener("input", search);
  needle.addEventListener("search", runSignal);
  for (const button of presets.querySelectorAll("button")) {
    button.addEventListener("click", () => {
      needle.value = button.dataset.query;
      search();
      runSignal();
    });
  }
  search();
  const observer = new IntersectionObserver(entries => {
    if (entries.some(entry => entry.isIntersecting)) {
      runSignal();
      observer.disconnect();
    }
  }, { threshold: .5 });
  observer.observe(document.querySelector(".processor"));
}

async function loadExample() {
  error.hidden = true;
  try {
    const files = await Promise.all(Array.from(sources, readSource));
    setUpSearch(files);
  } catch {
    error.hidden = false;
  }
}

document.querySelector("#retry").addEventListener("click", event => {
  event.preventDefault();
  loadExample();
});
loadExample();

const statusMessage = document.querySelector(".status");
let clearMessage;

function announce(message) {
  clearTimeout(clearMessage);
  statusMessage.textContent = message;
  clearMessage = setTimeout(() => { statusMessage.textContent = ""; }, 2200);
}

for (const button of document.querySelectorAll("[data-copy]")) {
  const code = document.getElementById(button.dataset.copy);
  const icon = button.querySelector("use");
  let reset;
  button.hidden = false;
  button.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(code.textContent);
      announce("Copied");
      icon.setAttribute("href", "#check");
      button.classList.add("success");
      clearTimeout(reset);
      reset = setTimeout(() => {
        button.classList.remove("success");
        icon.setAttribute("href", "#copy");
      }, 2200);
    } catch {
      window.getSelection().selectAllChildren(code);
      announce("Text selected. Copy it manually.");
    }
  });
}
