/*
 * test_kernel_identity.c - unit tests for the v1.9.88 kernel identity code
 * in rpm_secureboot_patcher.c (rpm_vercmp, rpm_pick_highest_nvr) and a
 * dumper for the identity-check shell fragment that test_kernel_identity.sh
 * runs against fixtures.
 *
 *   test_kernel_identity                 run the C unit tests
 *   test_kernel_identity --dump-check-sh print rpm_kernel_identity_check_sh()
 */
#include "../rpm_secureboot_patcher.h"

#include <stdio.h>
#include <string.h>

static int failures = 0;
static int checks = 0;

#define CHECK(cond, ...)                                   \
    do {                                                   \
        checks++;                                          \
        if (!(cond)) {                                     \
            failures++;                                    \
            fprintf(stderr, "FAIL %s:%d: ", __FILE__, __LINE__); \
            fprintf(stderr, __VA_ARGS__);                  \
            fprintf(stderr, "\n");                         \
        }                                                  \
    } while (0)

static int sign(int v) { return (v > 0) - (v < 0); }

static void test_vercmp(void) {
    static const struct { const char *a, *b; int want; } cases[] = {
        { "6.12.111", "6.12.109", 1 },
        { "6.12.109", "6.12.111", -1 },
        { "6.12.109", "6.1.183", 1 },      /* the defect: 6.12 > 6.1 */
        { "6.1.183", "6.12.87", -1 },
        { "6.12.96", "6.12.103", -1 },     /* numeric, not lexical */
        { "3.ph5", "3.ph5", 0 },
        { "10.ph5", "8.ph5", 1 },
        { "3.ph5", "13.ph5", -1 },
        { "1.0", "1.0.0", -1 },
        { "1.0~rc1", "1.0", -1 },
        { "1.0^git1", "1.0", 1 },
        { "1.0^git1", "1.0.1", -1 },
        { "1.0a", "1.0", 1 },
        { "1.0", "1.0a", -1 },
        { "001", "1", 0 },
        { "a", "1", -1 },
    };
    for (size_t i = 0; i < sizeof(cases) / sizeof(cases[0]); i++) {
        int got = sign(rpm_vercmp(cases[i].a, cases[i].b));
        CHECK(got == cases[i].want, "rpm_vercmp(%s, %s) = %d, want %d",
              cases[i].a, cases[i].b, got, cases[i].want);
    }
}

/* The Photon 5.0 stage/RPMS/x86_64 kernel set seen on the iter138 build host,
 * plus neighbours that must never be selected for linux-esx. */
static const char *const stage_rpms[] = {
    "linux-6.12.107-11.ph5.x86_64.rpm",
    "linux-esx-6.12.109-3.ph5.x86_64.rpm",
    "linux-esx-devel-6.12.111-3.ph5.x86_64.rpm",
    "linux-esx-6.12.107-10.ph5.x86_64.rpm",
    "linux-6.12.111-3.ph5.x86_64.rpm",
    "linux-esx-6.12.111-2.ph5.x86_64.rpm",
    "linux-esx-6.12.111-3.ph5.x86_64.rpm",
    "linux-esx-docs-6.12.111-3.ph5.noarch.rpm",
    "linux-esx-6.12.109-8.ph5.x86_64.rpm",
    "linux-esx-6.12.111-3.ph5.src.rpm",
    "linux-esx-mok-6.12.120-1.ph5.x86_64.rpm",
    "linux-esx-6.12.107-13.ph5.x86_64.rpm",
    "linux-esx-6.1.183-1.ph5.x86_64.rpm",
};
#define N_STAGE (sizeof(stage_rpms) / sizeof(stage_rpms[0]))

static void test_pick_highest(void) {
    char v[64], r[64];
    int idx = rpm_pick_highest_nvr(stage_rpms, N_STAGE, "linux-esx", v, sizeof(v), r, sizeof(r));
    CHECK(idx >= 0 && strcmp(stage_rpms[idx], "linux-esx-6.12.111-3.ph5.x86_64.rpm") == 0,
          "linux-esx pick = %s", idx >= 0 ? stage_rpms[idx] : "(none)");
    CHECK(strcmp(v, "6.12.111") == 0 && strcmp(r, "3.ph5") == 0, "linux-esx nvr = %s-%s", v, r);

    idx = rpm_pick_highest_nvr(stage_rpms, N_STAGE, "linux", v, sizeof(v), r, sizeof(r));
    CHECK(idx >= 0 && strcmp(stage_rpms[idx], "linux-6.12.111-3.ph5.x86_64.rpm") == 0,
          "linux pick = %s", idx >= 0 ? stage_rpms[idx] : "(none)");

    /* Independent of directory order: every rotation picks the same RPM. */
    for (size_t rot = 0; rot < N_STAGE; rot++) {
        const char *perm[N_STAGE];
        for (size_t i = 0; i < N_STAGE; i++) perm[i] = stage_rpms[(i + rot) % N_STAGE];
        idx = rpm_pick_highest_nvr(perm, N_STAGE, "linux-esx", v, sizeof(v), r, sizeof(r));
        CHECK(idx >= 0 && strcmp(perm[idx], "linux-esx-6.12.111-3.ph5.x86_64.rpm") == 0,
              "rotation %zu picks %s", rot, idx >= 0 ? perm[idx] : "(none)");
    }

    static const char *const none[] = {
        "linux-esx-devel-6.12.111-3.ph5.x86_64.rpm",
        "linux-esx-6.12.111-3.ph5.src.rpm",
        "linux-esx-.x86_64.rpm",
        "linux-esx-6.12.111.x86_64.rpm",
        "linux-esx-6.12.111-3.ph5.x86_64.rpm.bak",
    };
    idx = rpm_pick_highest_nvr(none, sizeof(none) / sizeof(none[0]), "linux-esx", v, sizeof(v), r, sizeof(r));
    CHECK(idx == -1, "no valid linux-esx entry, got index %d", idx);
}

static void test_fragment(void) {
    const char *sh = rpm_kernel_identity_check_sh();
    CHECK(sh && strstr(sh, "habv4_check_kernel_identity()"), "fragment defines habv4_check_kernel_identity");
    CHECK(sh && strstr(sh, "habv4_image_release()"), "fragment defines habv4_image_release");
    /* It is emitted verbatim into rpm scriptlets: a '%' would be macro-expanded. */
    CHECK(sh && strchr(sh, '%') == NULL, "fragment contains no '%%'");
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--dump-check-sh") == 0) {
        fputs(rpm_kernel_identity_check_sh(), stdout);
        return 0;
    }
    test_vercmp();
    test_pick_highest();
    test_fragment();
    printf("test_kernel_identity: %d checks, %d failures\n", checks, failures);
    return failures ? 1 : 0;
}
