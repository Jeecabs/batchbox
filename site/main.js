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

// The example is a snapshot of the four Rust files in v0.1.0.
const rows = document.querySelectorAll(".files-read li");
const limit = document.querySelector("#limit");
const fewer = document.querySelector("#fewer");
const more = document.querySelector("#more");
const reply = document.querySelector(".reply p");

function setLimit(count) {
  limit.value = count;
  document.querySelector("#script mark").textContent = count;
  fewer.disabled = count === 1;
  more.disabled = count === rows.length;
  rows.forEach((row, index) => {
    row.classList.toggle("filtered", index >= count);
    row.setAttribute("aria-hidden", String(index >= count));
  });
  const paths = document.createElement("strong");
  paths.textContent = count === 1 ? "1 path" : count + " paths";
  reply.replaceChildren("Your agent gets ", paths, count === 1 ? " and its line count." : " and their line counts.");
}

fewer.addEventListener("click", () => setLimit(Number(limit.value) - 1));
more.addEventListener("click", () => setLimit(Number(limit.value) + 1));
document.querySelector(".stepper").hidden = false;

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
