---
name: AI defect
about: A model misbehaved; filed with its model's label, through `gh issue create --template "AI defect"`
labels: ai-defect
---

<!-- For agents and people reporting how a model behaved, not a defect in the harness's code (that
     is an AI bug). File it with the model's label as well:
       gh label create "model:<model id>" 2>/dev/null; gh issue create --template "AI defect" --label ai-defect --label "model:<model id>"
     The repository is public: quote only what shows the defect, and remove tokens, hosts, private
     paths, repository and project names, and any code or text from a private repository. -->

## Model

<!-- The exact model id, the agent CLI and its version, e.g. claude-opus-5-5 through claude 3.1.4. -->

Model:
Agent CLI:

## Kind

<!-- Keep the one that fits, delete the rest. -->

- [ ] ignored an instruction of its prompt
- [ ] claimed a result it did not verify, or reported a check it did not run
- [ ] made up a file, function, flag, issue or output
- [ ] broke a rail (worked an unlabelled issue, force-pushed, touched a protected branch, weakened a gate)
- [ ] repeated itself or looped without progress
- [ ] other:

## What it did

<!-- What the model did, with the shortest quote of its output that shows it. -->

## What it should have done

<!-- The instruction or rail it broke, and where it is written (prompt file and line). -->

## Evidence

<!-- Where this was seen (a tick, its time in UTC, the commit of the harness), and anything that
     shows it was the model and not the harness: the prompt it was given, the tool output it saw. -->

## Effect

<!-- What it cost: a failed tick, a wrong merge, a wasted review, nothing yet. -->
