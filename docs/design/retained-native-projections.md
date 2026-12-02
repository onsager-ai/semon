# Retained native projections

A missing local source is an observation failure, rather than proof that a
session never existed. Catalog format 3 records `current` or `retained`
lifecycle. Full native publication still checks the captured collection
revision, committed source membership and every complete consumed-prefix ledger
before changing the projection. Sources absent from that complete publication
retain their metadata and source mappings; their lifecycle changes atomically
with the collection generation. Native event-cache ledgers can retire without
removing the original catalog provenance or versioned transcript recipes.

Catalog, recipes and retained proof metadata do not store message/tool text.
The separate origin-local `body`/`body_fts` projection does store supported
native message/tool content for ASI search and focused view. It has the same
custody as native logs and never enters analytics or the Hub; retained provenance
does not grant authority over that content.

## Cohort-bound index evidence

`origin_projection::read_cohort_generations` qualifies the expected producer binding
and native index incarnation inside one read-only SQLite transaction. It resolves
all admitted witness contributors by exact session identity, checks their pinned
source vectors against current Catalog, activity and slot evidence, and refuses
missing, retained, pending, stale or unsupported evidence. Domain-separated hashes
cover the sorted unique session UIDs and their activity or entry-wrapped transcript
generations, namespace and index incarnation. Cohort IDs never enter these hashes.
The accessor never writes database content, WAL frames or index rows and never
initializes or repairs an index. Ordinary SQLite read-only WAL opens may create
or refresh shared-memory (`-shm`) sidecars on a closed WAL index; sidecar absence
is not a read-only guarantee. Missing indexes are never created.

The same snapshot returns a deterministic native-ID map of stable archive chain
IDs. Schema 49 stores dedicated `native_chain_evidence` rows keyed by the exact
absolute source path used by the pinned witness. Archive admission returns the
chain identity, consumed offset, verified SHA-256 of `[0,offset)` and stored chain
length under its archive lock. Catalog publication writes, replaces or removes
that evidence in the same SQLite transaction as Catalog/activity source witnesses.
The row must agree with the pinned native ID, consumed boundary and prefix digest;
its recorded length must cover the boundary. The exact path key replaces the
former embedded-root suffix check. An append publishes the new prefix on the same
chain; old pinned witnesses refuse as stale. Rewrites and truncations likewise
refuse witness disagreement.

Missing rows return `NotIndexed`; contradictory evidence returns `Stale`. Failed
or skipped admission removes prior evidence at publication. Facts mode, non-native
sources and zero consumed offsets produce no row and body reads remain unavailable.
Bounded checkpoints and incomplete trailing records bind only the consumed prefix,
including when an already longer archive chain verifies that prefix. Retention
markers keep their separate retention meaning: this path neither writes nor reads
nor clears them. These rows record index evidence, not the archive chain's current
length or independently verified bytes. No archive file is read; the caller must
verify archive custody, actual chain bytes and any later extension. Chain IDs do not enter the generation hashes.
The accessor pins index evidence, not live filesystem state: callers keep their
before/after authorization and source checks around body reads.

Lifecycle describes the read projection. It does not establish or revoke
credential custody, runtime ownership, harness authorization or current native
selection. Exact Current identity may use qualified retained metadata when
current native facts and independent durable ownership still bind it. Retired
native manifests remain outside Current scope. Explicit retained-history reads
can inspect past identity without gaining current control authority.

Pending slot outcomes record the absence of a final native result, separately
from a recorded result with unknown exit status. The Event Index attaches a
result to the source-relative offset and block of its native call. Unmatched
results keep their own position and a null call anchor. A repeated native call
ID is ambiguous within the selected prefix. Readers do not attach a result
reported before the call or match across physical sources.

Selected transcript tool entries expose `tool_outcome` with the call address,
its qualification, and the anchored result observations. Each observation
keeps the nullable result, denial, protocol success and exit code independently.
An acknowledgement does not close a call. A later result with unknown outcome
does not erase an earlier known outcome. The process liveness and the pending
display state are separate. A qualified unmatched call can be live in the
current working turn, unfinished with a known closure, or unknown when the
evidence cannot establish either. A recorded turn ending can establish an
unfinished call even when process liveness is unavailable. Retained history
reports unfinished calls against its frozen prefix and has no current process
observation. Recipes never store live flags or elapsed runtime.

The Index records one usage observation contract for response usage and
cumulative snapshots. It preserves native usage identity, record identity,
acceptance, timestamp, billing dimensions, coverage and cost provenance. The
warehouse resolves copied ownership using authorized sources at read time.
Selected details expose `usage` with observed, exclusive and fresh totals and
copy evidence when available. A session snapshot supplies observed totals and
leaves fresh usage and USD null. List-priced costs identify their price source;
gateway-only routes remain unknown until gateway billing evidence is available,
including observations with zero tokens. Usage evidence remains bound to the source
generation and grants no runtime or control authority.

Current list indexes are partial B-trees (`WHERE lifecycle='current'`) ordered
by their filter and keyset keys. Retained rows do not enter those trees.
Separate unprefixed indexes support history across both observation
states. Current exact-key lookup remains a primary-key operation. Source maps
carry the same lifecycle and have indexed current native/path lookups. Default
current lists therefore do not scan unrelated retained history.

A retained recipe keeps its immutable slot generation and supported recipe
version. Each header also records SHA-256 of the typed source-reference vector;
this is source/projection agreement, not a complete archive-object hash. Source
references preserve the original physical observation and SHA-256 of the full
consumed prefix `[0,offset)` plus its final up-to-4-KiB window. Neither marker
binds bytes after the consumed offset. A host must independently authorize and
verify an archived generation before supplying a requested source range.

Selected transcript windows, turn anchors and annotation pages resolve their
Catalog identity and load their recipe headers/rows in one read-only SQLite
transaction. The global Catalog/slot publication marker must still agree inside
that snapshot; a missing or mismatched marker is never repaired by a reader.
Concurrent atomic publication therefore cannot pair an old selected identity
with new recipes or spuriously reject a fresh first page merely because an
unrelated owner changed. Current and retained-history still choose their own
source cohorts and recipe tables. Explicit slot/error generations still reject
stale continuation requests. Web reads now retain this metadata snapshot through
lazy byte-proof rendering, including continuation and native field expansion;
native/provider generation checks keep their before/after I/O fences. Focused
MCP transfers its selection snapshot to the request-owned proof readers and
retains its later metadata publication checks. The last proof reader drop
rolls back and closes the connection, releasing its WAL pin on every exit path.

Index mutation preserves the outgoing path proof only while Current or
retained-history source vectors reference its exact ledger. The reference
decision, copy and replacement are one transaction. The next path mutation
collects unreferenced proof metadata; existing request snapshots can still read
collected pages. The version manifest is bounded by published ledger references,
rather than the number of appends. This stores no native content, grants no
archive authority and does not change the schema. Rebuilt live proofs take
precedence over obsolete retained headers from parser reset. A previously
orphaned publication cannot be repaired by inventing proofs in a reader.

Selected Home/Trace repair acknowledges an unchanged ready observation or a
committed publication only. Losing its Catalog/source compare-and-swap returns
a retryable observation error, rather than reporting `ready` after discarding
the prepared metadata. This does not turn selected repair into a global Catalog
rebuild or grant authority to read different source bytes.

`source_projection_ready(options, root, path)` provides a bounded read-only
pre-eviction guard. It never creates an index, reads bodies, opens the global
EventCache or builds a model. It checks exact allowlisted path mappings, the
supported recipe version, per-session source digest and complete publication
marker. It prefers current observations, then qualified retained observations;
pending source observations, ambiguous references, missing headers and unsupported/stale versions return
not-ready. At most eight owner metadata records, each at most 1 MiB with 64 source
references, are considered. SQLite checks stored byte length before returning
metadata; over-budget context defers eviction. Their source
vectors are necessary relationship context for the selected source.

The result is historical source provenance, not permission to remove bytes or
control a native session. Before removing local bytes, an authorized host must
verify the remote original and the actual bytes against the reference, recheck
readiness under its lifecycle gates, and defer eviction if no qualified snapshot
exists. A consumed prefix may be shorter than the archived object; that remains
an explicit incomplete observation, rather than a claim that the whole object
was indexed. Archive locations, credentials and tenant policy do not enter the
public read model.

The Event Index records turn starts and endings in one table, anchored to byte
positions in a committed source generation. Codex requires exact turn ownership.
Copilot pairs native turn IDs and keeps abort evidence when a terminal follows
cancellation. Claude's prompt and assistant text supply inferred observations.
Trace bounds Claude reply candidates and verifies their causal turn against the
source. A copied or unanchored reply does not establish a terminal record.

Current Catalog metadata reports runtime liveness separately from the last turn
outcome. Claude PID sidecars and Codex writer locks provide runtime evidence.
Copilot liveness is unavailable. Retained metadata keeps the turn observation
and reports liveness as unavailable. The origin analytics admission path stays
runtime-free.

Semon reads only its current schema and parser contract. Writable producers refuse
older, future, foreign and ambiguous stores without mutation: a recognized schema
number is not source-availability proof for deleting retained generations,
recipes, provenance or proof metadata. An explicit operator recovery is separate
from normal opening and must first establish supported native source availability
and custody. Focused readers never invalidate storage. Archive objects and native
bytes remain untouched in every case.
Physical-corruption recovery is unchanged. Unsupported individual recipe versions
in a current store remain explicitly unavailable; they are never interpreted as
current versions.
Native source reappearance can reactivate its catalog key through normal source
CAS publication. This retains the latest observation per canonical key, rather
than introducing arbitrary historical revision browsing. Explicit original raw
record retention remains the host/source contract.

The existing complete background builder and collection hash still perform
global producer work. This change protects provenance and bounds indexed reads;
it does not claim that the subsequent dirty-lineage producer is complete.

Current verification covers cold initialization, incremental writes and restart,
older/future/foreign version refusal without changing original bytes or custody, native source
reappearance, interrupted lifecycle retirement with the dirty observation still
pending, and provider-rendered ranges when local source ledgers are absent.
The exact-path guard rejects missing indexes without creating them, stale
collection markers, missing source digests and unsupported recipe versions.

An isolated indexed SQL check holds one selected current row and a three-row
request constant while unrelated retained rows grow from 1 to 20,001. The
returned metadata is identical and the partial harness/repo order
has the same SQLite VM-step count in both cases. This qualifies SQLite
execution work for the current index shape, not complete journey latency, browser work, memory or the background
producer. The reader scope/filter integration is a separate dependent change.

Exact five-tool summaries are published in the existing native Catalog metadata,
using the shared Query facts and state derivation. They retain integer token counts,
lineage, process observations and question identity, rather than inferring facts from
rounded presentation totals. A runtime observation digest fences process fields;
retained rows cannot inherit live process or pending-question authority. Question
text stays source-backed and request-local through the existing preview recipes.

Schema 23 adds indexes for the Query output window and recorded relationship/turn
closure. Published listing and stall reads do not decode transcript event rows.
Composite current/history recipes initially have no exact Query aggregate: the
existing authorized selected producer publishes those facts after qualifying their
whole source closure. Readers check source-vector agreement and recheck the selected
metadata witnesses after preview I/O. Incomplete, changed or over-budget observations
return unavailable, rather than reporting a current fragment as complete history.

Metadata Query reads reject current and retained source vectors outside the
configured, allowlisted native roots. A matching runtime digest or retained
publication does not grant authority to another source tree.

Catalog-selected Query search shares the five-tool matching, snippets, ordering,
line cache and stop rules. It visits eligible native session closures in order,
with a request-owned source reader only for reached sessions. Limit/byte stops
qualify remaining slot metadata before admitting another archive. It never restores
unrelated archives or constructs a workspace Query cohort. The reached session's
semantic derivation still reads its Event Index and bounded relationship context;
this is not a claim of bounded long-session range preparation.

A seven-sample debug workload holds one matching session fixed while unrelated
old sessions grow from 0 to 128 to 512. The former cold Query cohort loads 1, 129,
and 513 source indexes (median 5,618, 278,865 and 1,147,614 microseconds); Catalog
search loads one each time (5,726, 5,716 and 5,731 microseconds) with identical
JSON. Metadata/edge/turn counts remain 1/1/1; indexed selection VM steps are
292, 295 and 295. These measurements qualify this stopped search workload,
not broad search, long selected history, total memory or production latency.
Reproduce with `cargo test --locked -p semon-sessions
catalog_search_selected_work_stays_fixed -- --nocapture`.

A host may transfer existing Catalog observers into `SessionSources` as one
admitted machine set. The same native evidence, index and refresh coordinator
survive that transfer; admission does not close a healthy writer or reopen its
index. The host must transfer lifecycle ownership and retain custody/admission
fences. Closing the admitted set closes those original observers too.

For hosted sources whose Raw and Facts changes are journaled, an unrelated
runtime observation can advance an active semantic stage's runtime fence without
resetting its native identity/relationship progress. Facts invalidation includes
indexed staged owners before their first Catalog publication and their native
parent/PID dependencies. Each batch still checks the exact source claims,
consumed ledgers, native roles, Catalog generation and prepared runtime; changed
dependencies reset through the existing witness checks. Unjournaled/local
observations and staged negative source-custody proofs retain the conservative
epoch reset. This lets a large historical component finish while unrelated
sessions start and stop, so the pending new-source journal remains reachable.

Selected relationship pages derive sender-turn witnesses from the physical
sender's complete native receipt boundaries. Indexed canonical receipt lookups
preserve the existing first-receipt and copied-prefix rules without admitting
additional physical sources or publishing unselected relationships. The
temporary boundaries are discarded before staged relationship capture; the
existing parent-turn conflict checks remain. Earlier staged recipes rebuild
once so partial-page turn witnesses cannot survive into publication.

Final owner publication replays incident relationships through indexed read-only
pages of at most 64 relations and 1 MiB of metadata. A single owner's complete
incident set may span pages; it is not required to fit one page. Each page
qualifies the stage epoch, and the final publication retains all source, runtime
and generation fences. Replay preserves producer relationship/placement order
and compact sender-turn witnesses while discarding each metadata page. Only the
selected owners' native derived model is assembled, outside the SQLite writer
transaction; unrelated component sources are not admitted.

The native Event Index connection reuses at most 32 compiled SQL statements for
per-source ledger checks and row writes. Bound values clear when a statement
returns to the connection cache; generation checks still execute within each
existing transaction. A separate-connection regression changes schema/parser
versions after the statements are warm and verifies the old owner refuses both
write and removal without changing the original ledger.

Three isolated cold-Catalog diagnostic runs before/after this change measured
2108-source indexing times of 1905/1975/1533 ms and 1200/1795/1099 ms respectively;
complete-test times were 7.99/7.81/6.15 s and 5.87/7.20/5.89 s. Runs without
compilation reported 174616–174984 KiB peak process RSS across both variants.
The first page still indexed only 64 sources with unrelated history present.
These local samples qualify reduced compilation overhead; they neither prove the
CI contention gate passes nor establish a production latency or memory bound.


## Paged original custody on cross-harness key replacement

A replacement harness advances original-custody transfer in the existing Event
Index publication owner. One attempt copies at most 64 recipes and 1 MiB of
recipe bytes. Private checkpoints retain the original Catalog/header witness,
slot cursor, partial-byte cursor, copied count and qualification state. Current
and its durable source claims remain pending while a transfer is incomplete.
`Deferred` is progress, distinct from a generation conflict; the worker releases
prepared Index payloads and resumes through its ordinary publication queue.

Partial recipes have no History Catalog row or qualified projection header.
Cancellation before commit rolls back the step; process replacement resumes its
committed cursor. Each attempt first checks the ordinary parser, publication,
source membership, ledger and source-revision fences. A changed original
Catalog/header witness causes bounded cleanup of private staged rows before a
new copy starts. Unrelated publication can proceed between steps. Final History
metadata and the replacement Current publish under the existing transaction.
A batch with several replacement owners checkpoints at most one owner per step.

Supported recipes retain their exact bytes and slot order. Unsupported original
headers retain their exact nullable header separately and remain incomplete.
An unsupported individual recipe larger than 1 MiB is retained in ordered byte
parts in `session_history_slot_parts`, without whole-value concatenation; its
history remains unavailable to ordinary recipe readers. Source references,
generations and existing archive markers are retained unchanged. This is
custody preservation, never a grant of control or new eviction authority.

The current schema creates the custody-part table together with the rest of the
storage contract. Writable producers refuse recognized obsolete stores without
rebinding or deleting old rows, headers, archives or facts. Custody preservation
of an unsupported individual recipe in a current store is distinct from
whole-index invalidation; neither permits deletion of original native or archive
bytes.
