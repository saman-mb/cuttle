# Unattended review

Installation does not configure a schedule. A user who already runs an unattended review must select the project directory, a named local model and an approved private output destination. Use the same checks as [the manual review](../SKILL.md).

Run from the original working directory and confirm the model can be pinned locally before collecting evidence. Use `cuttle swarm history` for that project only. If the model is unavailable, the cluster is busy or any requirement is missing, report a skip and exit. Never wait in a loop, change configuration, open a review or publish a result.

Keep output private. Use a distinct file for each approved proposal. If there is no approved destination, return only the summary to the local caller. Leave scheduling, retention and publication to the operator.
