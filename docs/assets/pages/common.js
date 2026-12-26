const menu = document.querySelector("#menu");
const nav = document.querySelector("#navigation");
function setMenu(open) {
  menu.setAttribute("aria-expanded", open);
  nav.classList.toggle("open", open);
}
menu.addEventListener("click", () => {
  setMenu(!nav.classList.contains("open"));
  if (nav.classList.contains("open")) nav.querySelector("a").focus();
});
document.addEventListener("click", event => {
  if (!menu.contains(event.target)) setMenu(false);
});
document.addEventListener("keydown", event => {
  if (event.key === "Escape" && nav.classList.contains("open")) {
    setMenu(false);
    menu.focus();
  }
});

const command = document.querySelector("#command");
const copy = document.querySelector("#copy");
const message = copy.querySelector("span");
let reset;
copy.addEventListener("click", async () => {
  const text = command.textContent;
  try {
    await navigator.clipboard.writeText(text);
    if (text !== command.textContent) return;
    message.textContent = "Copied";
  } catch {
    window.getSelection().selectAllChildren(command);
    message.textContent = "Selected";
  }
  clearTimeout(reset);
  reset = setTimeout(() => message.textContent = "Copy", 2000);
});
