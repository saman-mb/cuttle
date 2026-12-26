for (const link of document.querySelectorAll('a[aria-haspopup="dialog"]')) {
  const dialog = document.getElementById(link.getAttribute("aria-controls"));
  const video = dialog.querySelector("video");
  link.addEventListener("click", event => {
    if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey || !dialog.showModal) return;
    event.preventDefault();
    dialog.showModal();
    video.play().catch(() => { /* Native controls remain available. */ });
  });
  dialog.addEventListener("close", () => video.pause());
  dialog.addEventListener("click", event => {
    if (event.target === dialog && !dialog.matches(":hover")) dialog.close();
  });
}

const installs = {
  shell: command.textContent,
  cargo: "cargo install cuttle-local-llm --root ~/.local",
  source: "cargo install --git https://github.com/saman-mb/cuttle.git --root ~/.local"
};
const tasks = {
  command: ["Trivial", "How do I list running processes?", "A single command can go to a small model in the first tier."],
  bug: ["Normal", "Fix the date parser and add a regression test.", "Routine code changes go to a general-purpose model in the normal tier."],
  design: ["Heavy", "Design a resilient queue for our build workers.", "Architecture decisions can use a more capable model in the heavy tier."]
};

const methods = document.querySelectorAll("[data-install]");
const examples = document.querySelectorAll("[data-task]");
methods.forEach(button => {
  button.onclick = () => location.hash = "install/" + button.dataset.install;
});
examples.forEach(button => {
  button.onclick = () => location.hash = "routing/" + button.dataset.task;
});
function render() {
  const [section, choice] = location.hash.slice(1).split("/");
  const method = section === "install" && Object.hasOwn(installs, choice) ? choice : "shell";
  const task = section === "routing" && Object.hasOwn(tasks, choice) ? choice : "command";
  methods.forEach(button => button.setAttribute("aria-pressed", button.dataset.install === method));
  examples.forEach(button => button.setAttribute("aria-pressed", button.dataset.task === task));
  command.textContent = installs[method];
  message.textContent = "Copy";
  const [tier, prompt, description] = tasks[task];
  document.querySelector("#prompt").textContent = "“" + prompt + "”";
  document.querySelector("#tier").textContent = tier;
  document.querySelector("#result").textContent = description;
  if (choice && (section === "install" || section === "routing")) {
    document.getElementById(section).scrollIntoView({block:"nearest"});
  }
}
window.addEventListener("hashchange", render);
render();
