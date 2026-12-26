const steps = [
  {
    phase: "Planning", total: "6 pages queued", title: "Split the job", action: "Send tasks",
    text: "Each page can change independently. In this example, Cuttle has already confirmed the job is worth splitting and three workers are available.",
    states: ["queued", "queued", "queued", "queued", "queued", "queued"]
  },
  {
    phase: "Assigning pages", total: "3 workers active", title: "Work in parallel", action: "Check links",
    text: "Each worker takes one page at a time in a separate workspace. When it finishes, it picks up the next page. All three can work at once.",
    states: ["editing", "queued", "editing", "queued", "editing", "queued"]
  },
  {
    phase: "Checking links", total: "5 of 6 passed", title: "Catch a mistake", action: "Retry Login",
    text: "The Login link goes to the old help center. The coordinator catches it by comparing each link with the expected address. The other five pages passed.",
    states: ["passed", "passed", "failed", "passed", "passed", "passed"]
  },
  {
    phase: "Retrying Login", total: "1 page in review", title: "Retry just the failed task", action: "Run checks",
    text: "Worker 2 gets one more attempt at the Login page. The coordinator keeps the five correct edits. A second failed check would leave Login open for review.",
    states: ["passed", "passed", "retrying", "passed", "passed", "passed"]
  },
  {
    phase: "Complete", total: "6 of 6 passed", title: "Check the whole job", action: "Start over",
    text: "The corrected link passes. The coordinator combines the edits and verifies that all six links point to the new help center and no other text changed.",
    states: ["passed", "passed", "passed", "passed", "passed", "passed"]
  }
];

const demo = document.querySelector("#demo");
const back = document.querySelector("#back");
const advance = document.querySelector("#advance");
const pages = [...document.querySelectorAll(".workers ul li")].map(item => {
  const label = document.createElement("span");
  item.append(label);
  return label;
});

function currentStep() {
  const match = location.hash.match(/^#demo\/([1-5])$/);
  return match ? Number(match[1]) - 1 : 0;
}

back.onclick = () => location.hash = "demo/" + Math.max(1, currentStep());
advance.onclick = () => location.hash = "demo/" + ((currentStep() + 1) % steps.length + 1);

function showStep() {
  const index = currentStep();
  const step = steps[index];
  document.querySelector("#phase").textContent = step.phase;
  document.querySelector("#summary").textContent = step.total;
  document.querySelector("#step").textContent = (index + 1) + " of " + steps.length + " · " + step.title;
  document.querySelector("#explanation").textContent = step.text;
  pages.forEach((label, i) => {
    label.dataset.status = step.states[i];
    label.textContent = step.states[i];
  });
  advance.querySelector("span").textContent = step.action;
  if (index === 0 && document.activeElement === back) advance.focus({preventScroll:true});
  back.disabled = index === 0;
  if (location.hash.startsWith("#demo/")) demo.scrollIntoView({block:"nearest"});
}
window.addEventListener("hashchange", showStep);
showStep();
