/* pr_check_urlhealth.h — CheckURLHealth orchestrator (Phase 6a scaffold).
 *
 * Mirrors photonos-package-report.ps1 L 1574-4934 in surface but only
 * the minimal call chain is wired in 6a:
 *
 *   1. Look up the task in the Source0LookupData table (Phase 3a).
 *   2. Apply the per-spec exception hook (Phase 3b stub).
 *   3. Run pr_source0_substitute on the resolved Source0 (Phase 4).
 *   4. Probe with urlhealth() (Phase 5).
 *   5. Compose the 12-column .prn row from PS L 4933.
 *
 * Phase 6b-6f will progressively flesh out the columns currently
 * stubbed to "":
 *   - version comparison, UpdateAvailable           → Phase 6b
 *   - git tag enumeration (HeapSort + Versioncompare)→ Phase 6c
 *   - anomaly handlers (PS L 2205-3000)             → Phase 6d
 *   - multi-branch diff reports                      → Phase 6e
 *
 * The function returns a malloc'd row string the caller frees. NULL on
 * memory error. The row is NOT terminated by a newline — pr_prn_append_rows
 * adds that.
 */
#ifndef PR_CHECK_URLHEALTH_H
#define PR_CHECK_URLHEALTH_H

#include "pr_types.h"
#include "source0_lookup.h"

/* Returns a malloc'd 12-column comma-separated row mirroring PS L 4933.
 * Columns currently stubbed to "" are commented as such inside the body.
 *
 * `clone_root`: directory under which per-repo clones live. When set
 * (non-NULL and non-empty) AND the Source0Lookup row exposes a
 * gitSource, runs the Phase 6d local-clone + `git tag -l` chain to
 * populate columns 5 (UpdateAvailable) and 10 (UpdateDownloadName).
 *
 * Pass NULL/"" to skip the git step entirely (used by the existing
 * unit tests so they stay offline-hermetic).
 *
 * `exclusion_list`: comma-separated, case-insensitive substring list
 * matched against `repo_name` (extracted from `gitSource`'s `.git`
 * URL). When matched, the per-repo clone under `clone_root` is NOT
 * created — mirrors PS PR #84 (PS L 2376-2392, 3665-3679, 4020-4034).
 * Pass NULL/"" to disable. Tag detection falls through cleanly to
 * the no-`.git` path. */
/* M124: `working_dir` is the operator's --workingDir (root of the
 * photon-<branch>/SPECS trees). Used ONLY by the M122 ModifySpecFile
 * port to locate the source spec file and place SPECS_NEW_C/ alongside.
 * The other paths (clone_root, exclusion_list) already point at the
 * upstream-clones tree which can sit under a different root. Pass NULL
 * to disable the modify-spec side-effect (mirrors PR_MODIFY_SPEC unset). */
char *check_urlhealth(pr_task_t                       *task,
                      const pr_source0_lookup_table_t *lookup_table,
                      const char                      *clone_root,
                      const char                      *exclusion_list,
                      const char                      *working_dir);

/* The M57 pin URL for `spec` when that pin is opted in to moving the
 * rewritten spec's Source0 into the pin's directory (only sendmail.spec),
 * else NULL. check_urlhealth passes it to pr_modify_spec_file only when
 * the pin is applied (newer than the spec). */
const char *pr_m57_source0_pin(const char *spec);

#endif /* PR_CHECK_URLHEALTH_H */
