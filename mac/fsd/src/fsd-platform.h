/* SPDX-License-Identifier: GPL-2.0-or-later */
/* What the file service asks of its host beyond POSIX: macOS, or Linux under guesthouse-kosm-helper. */
#pragma once

#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/xattr.h>
#include <unistd.h>
#include "wire.h"

#ifdef __APPLE__

#include <dispatch/dispatch.h>
#include <libproc.h>

/* Where the kernel says this descriptor's file is now. */
static bool fd_path(int fd, char path[PATH_MAX])
{
    return !fcntl(fd, F_GETPATH, path);
}

/* Opens a path none of whose components is a symlink. */
static int open_exact(const char *path, int flags)
{
    return open(path, flags | O_NOFOLLOW_ANY);
}

static int set_xattr(int fd, const char *name, const void *value, size_t len)
{
    return fsetxattr(fd, name, value, len, 0, 0);
}

static ssize_t get_xattr(int fd, const char *name, void *value, size_t len)
{
    return fgetxattr(fd, name, value, len, 0, 0);
}

static size_t entry_namelen(const struct dirent *entry)
{
    return entry->d_namlen;
}

/* Before opening the export, require only the two anonymous pipes, stderr for
 * startup diagnostics, and (in --shm mode) the inherited data SHM fd (3) and
 * host-private control SHM fd (4). Check one extra slot to catch overflow. */
static bool service_pipes(bool expect_shm)
{
    struct proc_fdinfo fds[6];
    int expected = expect_shm ? 5 : 3;
    int bytes = proc_pidinfo(getpid(), PROC_PIDLISTFDS, 0, fds, sizeof(fds));
    if (bytes != expected * (int)sizeof(*fds)) {
        return false;
    }
    bool saw_in = false, saw_out = false, saw_err = false;
    bool saw_shm = false, saw_ctrl = false;
    for (int i = 0; i < expected; i++) {
        int fd = fds[i].proc_fd;
        uint32_t type = fds[i].proc_fdtype;
        if (fd == STDIN_FILENO && type == PROX_FDTYPE_PIPE) {
            saw_in = true;
        } else if (fd == STDOUT_FILENO && type == PROX_FDTYPE_PIPE) {
            saw_out = true;
        } else if (fd == STDERR_FILENO) {
            saw_err = true;
        } else if (expect_shm && fd == GHFS_SHM_FD && type == PROX_FDTYPE_PSHM) {
            saw_shm = true;
        } else if (expect_shm && fd == GHFS_CTRL_FD && type == PROX_FDTYPE_PSHM) {
            saw_ctrl = true;
        } else {
            return false;
        }
    }
    return saw_in && saw_out && saw_err && (!expect_shm || (saw_shm && saw_ctrl));
}

#else

#include <linux/openat2.h>
#include <sys/prctl.h>
#include <sys/syscall.h>

#define st_atimespec st_atim
#define st_mtimespec st_mtim
#define st_ctimespec st_ctim
#define O_EVTONLY O_PATH
#define MOST_ASKED 65536
#define RENAME_EXCL RENAME_NOREPLACE
#define renameatx_np renameat2

static bool fd_path(int fd, char path[PATH_MAX])
{
    char link[32];
    snprintf(link, sizeof(link), "/proc/self/fd/%d", fd);
    ssize_t len = readlink(link, path, PATH_MAX - 1);
    if (len <= 0) {
        return false;
    }
    path[len] = '\0';
    return path[0] == '/';
}

static int open_exact(const char *path, int flags)
{
    struct open_how how = { .flags = (uint64_t)flags, .resolve = RESOLVE_NO_SYMLINKS };
    return (int)syscall(SYS_openat2, AT_FDCWD, path, &how, sizeof(how));
}

static int set_xattr(int fd, const char *name, const void *value, size_t len)
{
    return fsetxattr(fd, name, value, len, 0);
}

static ssize_t get_xattr(int fd, const char *name, void *value, size_t len)
{
    return fgetxattr(fd, name, value, len);
}

static size_t entry_namelen(const struct dirent *entry)
{
    return strlen(entry->d_name);
}

/* As on the Mac. There is no listing without /proc, which the sandbox keeps closed, so ask for each
 * descriptor there usually could be, and close any beyond those: there may be a billion. */
static bool service_pipes(bool expect_shm)
{
    struct stat st;
    for (int fd = STDIN_FILENO; fd <= STDOUT_FILENO; fd++) {
        if (fstat(fd, &st) || !S_ISFIFO(st.st_mode)) {
            return false;
        }
    }
    int next = STDERR_FILENO + 1;
    for (; expect_shm && next <= GHFS_CTRL_FD; next++) {
        if (fstat(next, &st) || !S_ISREG(st.st_mode)) {
            return false;
        }
    }
    long most = sysconf(_SC_OPEN_MAX);
    if (most < next || most > MOST_ASKED) {
        most = MOST_ASKED;
    }
    for (int fd = next; fd < most; fd++) {
        if (fcntl(fd, F_GETFD) >= 0) {
            return false;
        }
    }
    return !syscall(SYS_close_range, (unsigned)most, ~0U, 0) &&
           fcntl(STDERR_FILENO, F_GETFD) >= 0;
}

/* The little of libdispatch the service uses: serial queues, and a group to wait for. */
typedef struct Task {
    struct Task *next;
    struct Group *group;
    void (*run)(void *);
    void *arg;
} Task;

typedef struct Group {
    pthread_mutex_t lock;
    pthread_cond_t idle;
    size_t pending;
} *dispatch_group_t;

typedef struct Queue {
    pthread_mutex_t lock;
    pthread_cond_t ready;
    Task *head, **tail;
} *dispatch_queue_t;

#define DISPATCH_QUEUE_SERIAL NULL
#define DISPATCH_TIME_FOREVER 0

static dispatch_group_t dispatch_group_create(void)
{
    struct Group *group = calloc(1, sizeof(*group));
    if (!group || pthread_mutex_init(&group->lock, NULL) || pthread_cond_init(&group->idle, NULL)) {
        _exit(1);
    }
    return group;
}

static void *queue_thread(void *opaque)
{
    struct Queue *queue = opaque;
    for (;;) {
        pthread_mutex_lock(&queue->lock);
        while (!queue->head) {
            pthread_cond_wait(&queue->ready, &queue->lock);
        }
        Task *task = queue->head;
        queue->head = task->next;
        if (!queue->head) {
            queue->tail = &queue->head;
        }
        pthread_mutex_unlock(&queue->lock);

        task->run(task->arg);
        pthread_mutex_lock(&task->group->lock);
        if (!--task->group->pending) {
            pthread_cond_broadcast(&task->group->idle);
        }
        pthread_mutex_unlock(&task->group->lock);
        free(task);
    }
    return NULL;
}

static dispatch_queue_t dispatch_queue_create(const char *name, void *serial)
{
    (void)name;
    (void)serial;
    struct Queue *queue = calloc(1, sizeof(*queue));
    pthread_t thread;
    if (!queue || pthread_mutex_init(&queue->lock, NULL) || pthread_cond_init(&queue->ready, NULL)) {
        _exit(1);
    }
    queue->tail = &queue->head;
    if (pthread_create(&thread, NULL, queue_thread, queue) || pthread_detach(thread)) {
        _exit(1);
    }
    return queue;
}

static void dispatch_group_async_f(dispatch_group_t group, dispatch_queue_t queue, void *arg,
                                   void (*run)(void *))
{
    Task *task = malloc(sizeof(*task));
    if (!task) {
        run(arg);
        return;
    }
    *task = (Task){ .group = group, .run = run, .arg = arg };
    pthread_mutex_lock(&group->lock);
    group->pending++;
    pthread_mutex_unlock(&group->lock);
    pthread_mutex_lock(&queue->lock);
    *queue->tail = task;
    queue->tail = &task->next;
    pthread_cond_signal(&queue->ready);
    pthread_mutex_unlock(&queue->lock);
}

static void dispatch_group_wait(dispatch_group_t group, int forever)
{
    (void)forever;
    pthread_mutex_lock(&group->lock);
    while (group->pending) {
        pthread_cond_wait(&group->idle, &group->lock);
    }
    pthread_mutex_unlock(&group->lock);
}

#endif
