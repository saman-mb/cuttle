# Specialist routing evaluation

Run `python3 tools/routing_eval.py` to emit labeled JSONL and
`python3 tools/routing_eval.py --score predictions.jsonl` to score external
predictions. Pass only the prompt to a model. The identifier encodes the
label and must stay in the scoring harness. Return predictions with the same
id and fields tier, profile, speed_role and intelligence_role. Missing answers
count against the total. Test the scorer with
`python3 -B -m unittest discover -s tools -p test_routing_eval.py`.

These are synthetic policy regression fixtures. The 512 rows come from 16
templates, with one template per tier held out. The role labels represent
policy after tier selection. They do not model tool-dependent floors or
measure independent real-world accuracy. Never train on the evaluation set.

## Training proposal

1. Gather a separate corpus of licensed or synthetic examples for supervised
   training. Include tool requirements, short ambiguous prompts, follow-ups,
   multilingual requests and conflicts between a simple slice and a complex
   objective. Exclude private traces. Deduplicate by task family before splitting.
2. Label overall profile and individual worker difficulty separately. Have two
   reviewers resolve disagreements and freeze at least 500 independently
   authored unseen cases. Keep host names, model IDs and hardware out of labels.
3. Compare the current evaluator and heuristic baseline against a small CPU
   encoder with separate classification heads. Calibrate abstention on a
   development set. Keep deterministic guardrails outside the learned model.
4. Report per-class recall, dangerous under-routing, invalid outputs, fallback
   fraction, coverage, confidence intervals, median and tail latency, and
   incremental resident memory. Compare both profiles on identical tasks.
   Proposed targets are 99% profile and 95% worker agreement, median under
   100 ms and under 2 GB additional memory. Inspect errors before deployment.
5. Keep training, model publication and automatic installation separate
   decisions. No model is selected by this offline suite.

## End-to-end routing policy fixtures

Run `cargo test --test rs_routing_cases` for 100 versioned, synthetic cases
in `tests/fixtures/routing-v1.jsonl`. Each row supplies an overall objective,
a worker instruction, tool availability and two scripts of evaluator replies.
A question mark separates a low-confidence reply from its independent review.
An invalid reply exercises the heuristic fallback. Ambiguous worker cases
also include a long earlier response to check that the current instruction
reaches both evaluations.

The test sends requests through the HTTP router to loopback fixtures and
checks the chosen profile, worker pool, host and model ID sent to the engine.
When both hosts are online, only the right host belongs to the pool. With
neither available, the expected result is a refusal for the selected pool.
The labels test routing behavior given the scripted replies. Measuring a
model's classification accuracy requires separate predictions.
