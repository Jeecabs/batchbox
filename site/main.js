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

async function readSource(row) {
  const path = row.querySelector("span").textContent;
  const response = await fetch(path);
  if (!response.ok) throw new Error("Could not load " + path);
  const source = await response.text();
  const lines = source.split("\n");
  if (lines.at(-1) === "") lines.pop();
  return { row, path, lines };
}

function renderMatch({ path, number, text, query, reply }) {
  const match = document.createElement("div");
  const link = document.createElement("a");
  link.href = "https://github.com/Jeecabs/batchbox/blob/main/" + path + "#L" + number;
  link.textContent = path + ":" + number;

  // Each example pairs a written reply with the source line that supports it.
  if (reply) {
    match.className = "excerpt";
    const answer = document.createElement("p");
    answer.textContent = reply;
    link.title = text;
    match.append(answer, link);
    return match;
  }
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
  const scan = document.querySelector(".scan");
  const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");
  const browse = document.querySelector(".browse");
  const questions = presets.querySelectorAll("button");
  let selected = presets.querySelector('[aria-pressed="true"]');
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
    const query = needle.value || selected.dataset.query;
    const reply = needle.value ? null : selected.dataset.reply;
    document.querySelector("#answer-label").textContent = reply ? "Example reply" : "Matching code";
    for (const question of questions) {
      question.setAttribute("aria-pressed", String(!needle.value && question === selected));
    }
    matches = [];
    for (const { row, path, lines } of files) {
      const start = matches.length;
      lines.forEach((line, index) => {
        if (!line.includes(query)) return;
        matches.push({ path, number: index + 1, text: line.trim(), query, reply });
      });
      row.classList.toggle("hit", matches.length > start);
    }

    document.querySelector("#script mark").textContent = JSON.stringify(query);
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
  for (const button of questions) {
    button.addEventListener("click", () => {
      selected = button;
      needle.value = "";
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
