# Native home pilot

This is a bounded, optional, non-blocking Duhem pilot for Semon issue #501. It checks `M2.native_homes.configured_roots` against Claude and Codex fixture sessions using a CI-built Semon release binary. It is a standalone leaf check and does not change the required Rust CI workflow.

Run it from the repository root with Duhem 0.9.7 and a downloaded `semon-linux-x86_64` artifact:

```sh
.duhem/native-homes/run.sh \
  --bin /path/to/semon \
  --evidence-dir /tmp/semon-duhem-evidence \
  --candidate-sha <40-character-commit-sha> \
  --artifact-url https://github.com/onsager-ai/semon/actions/runs/<run-id>
```

The evidence directory must not already exist. It retains `report.json`, `exit-code.txt`, `metadata.json`, and the Duhem evidence database on either pass or failure. The temporary fixture is removed when the runner exits. Review the JSON verdict and require all four steps to pass before treating the pilot run as successful.
