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

The evidence directory must not already exist. Once `duhem run` executes, the runner retains `report.json`, `exit-code.txt`, `metadata.json`, and the Duhem evidence database on either pass or failure. A `duhem validate` failure exits before creating the evidence directory. The temporary fixture is removed when the runner exits.

Acceptance requires the named check `native-homes-configured-roots` and all four assertions passing. The `cli/invoke` steps can complete with nonzero exit codes while Duhem still emits a report, so check the assertions and the report verdict together.

For each UTC date counted as a successful pilot run, verify that the successful `release-binary.yml` run's `head_sha` matches `--candidate-sha`. Record that run's `--artifact-id` and the runner's `binary_sha256` from `metadata.json` alongside the date.
