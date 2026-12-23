/* SPDX-License-Identifier: GPL-2.0-or-later */
#pragma once

#include <fcntl.h>
#include <limits.h>
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>

#define GHFS_QUARANTINE "com.apple.quarantine"

#ifdef __APPLE__

#define GHFS_MODE "com.ruxn.guesthouse.project-mode"

/* Private libSystem interface. Never substitute an unsandboxed service. */
extern int sandbox_init_with_parameters(const char *, uint64_t,
                                        const char *const [], char **)
    __attribute__((weak_import));

static bool sandbox_export(int fd, bool writable, bool project, bool quarantine, char root[PATH_MAX])
{
    static const char profile[] =
        "(version 1)"
        "(deny default)"
        "(allow file-read-data file-read-metadata (subpath (param \"ROOT\")))"
        "(define below-root (require-all (subpath (param \"ROOT\"))"
        " (require-not (literal (param \"ROOT\")))))"
        "(if (string=? (param \"WRITE\") \"yes\")"
        " (allow file-write-data file-write-create file-write-unlink below-root))"
        "(if (string=? (param \"METADATA\") \"yes\")"
        /* macOS checks futimens against file-write* even when file-write-times
         * is granted. Restrict it to project descendants and exclude unrelated
         * metadata operations. */
        " (allow file-write* below-root))"
        "(deny file-write-acl file-write-flags file-write-owner file-write-mode"
        " file-write-xattr file-write-setugid)"
        "(if (string=? (param \"PROJECT\") \"yes\")"
        " (allow file-read-xattr (require-all below-root (xattr \"" GHFS_MODE "\"))))"
        "(if (string=? (param \"METADATA\") \"yes\")"
        " (allow file-write-xattr (require-all below-root (xattr \"" GHFS_MODE "\"))))"
        "(if (string=? (param \"QUARANTINE\") \"yes\")"
        " (allow file-write-xattr (require-all below-root (xattr \"" GHFS_QUARANTINE "\"))))";
    const char *const params[] = {
        "ROOT", root, "WRITE", writable ? "yes" : "no",
        "PROJECT", project ? "yes" : "no",
        "QUARANTINE", writable && quarantine ? "yes" : "no",
        "METADATA", writable && project ? "yes" : "no", NULL,
    };

    /* Use the directory we pinned, including its actual spelling on disk.
     * The path is data, never part of the profile source. */
    if (!sandbox_init_with_parameters || fcntl(fd, F_GETPATH, root) ||
        root[0] != '/' || !root[1] ||
        sandbox_init_with_parameters(profile, 0, params, NULL)) {
        return false;
    }

    /* Verify we can still open the pinned directory under the new policy. */
    int check = openat(fd, ".", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    if (check < 0) {
        return false;
    }
    close(check);
    return true;
}

#else

/* Linux lets a file's owner have attributes only under "user." */
#define GHFS_MODE "user.com.ruxn.guesthouse.project-mode"

/* guesthouse-kosm-helper enters Landlock and seccomp before it starts this program, which can't leave
 * either. Never run outside them: the shared folder's own parent has to be out of reach. */
static bool sandbox_export(int fd, bool writable, bool project, bool quarantine, char root[PATH_MAX])
{
    (void)writable;
    (void)project;
    if (quarantine || !fd_path(fd, root) || !root[1] || prctl(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0) != 1) {
        return false;
    }
    int outside = openat(fd, "..", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    if (outside >= 0 || errno != EACCES) {
        if (outside >= 0) {
            close(outside);
        }
        return false;
    }
    int check = openat(fd, ".", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    if (check < 0) {
        return false;
    }
    close(check);
    return true;
}

#endif
