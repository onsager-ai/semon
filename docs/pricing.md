# Pricing data

The dated API-equivalent price table lives in [`crates/semon-sessions/src/pricing.json`](../crates/semon-sessions/src/pricing.json). It supplies reference metadata and the four-field compatibility output. Step cost uses the models.dev rate interval covering the execution time. See [runtime pricing](runtime-pricing.md).

The weekly pricing workflow reads the official Anthropic and OpenAI pricing pages. It opens or updates one review PR when a price or model changes. If a page cannot be parsed, it leaves the table alone and opens or updates a `pricing` issue with the error. Saved trimmed HTML fixtures exercise the parsers offline; the generator refreshes them together with the table when prices or models change.

The two OpenAI compatibility rows that are not on the official page are marked `sync: false` and keep their legacy display rates; their cost-calculation rates stay unset until the page verifies them.

Use the [dated rate backfill](runtime-pricing.md#backfill-rates-with-dated-modelsdev-evidence)
to import historical models.dev rates into a staged runtime history. Each
interval requires a pinned upstream commit and UTC date for the exact rate.
Preview the merge with `semon pricing backfill-history --input FILE --dry-run`,
then compare staged estimates and rate dimensions with the baseline.
`reported_usd` continues to depend on native or receipt evidence.

See the [requested-route pilot](requested-route-pilot.md) for the prospective origin-local standard-list comparison.
