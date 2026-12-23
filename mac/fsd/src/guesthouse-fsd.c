/* SPDX-License-Identifier: GPL-2.0-or-later */
/* The file service for a directory selected on the host. The dispatcher
 * owns all mutations and handle state. Workers read from duplicated descriptors. */
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <signal.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/xattr.h>
#include <time.h>
#include <unistd.h>
#include "fsd-platform.h"
#include "fsd-sandbox.h"
#include "wire.h"

#define MAX_NODES 32768
/* Keep a quarter of node slots for uncached lookups even when the guest
 * retains old dentries. The helper cannot release an inode before FORGET. */
#define CACHE_NODE_LIMIT (MAX_NODES * 3 / 4)
/* Open-addressing hash table at <= 50% load factor for O(1) inode lookup. */
#define INO_HASH_SIZE (MAX_NODES * 2)
#define INO_HASH_MASK (INO_HASH_SIZE - 1)
#define MAX_DIRS 32
#define MAX_HANDLES 1024
#define MAX_ENTRIES 32768
#define MAX_NAME_BYTES 255
#define MAX_LISTING_BYTES (MAX_ENTRIES * FUSE_DIRENT_ALIGN(FUSE_NAME_OFFSET + MAX_NAME_BYTES))
#define GHFS_NOFILE_RESERVE (MAX_HANDLES + MAX_DIRS + 256)
#define GHFS_NOFILE_TARGET (MAX_NODES + GHFS_NOFILE_RESERVE)

_Static_assert((MAX_NODES & (MAX_NODES - 1)) == 0, "MAX_NODES must be a power of two");
_Static_assert((INO_HASH_SIZE & (INO_HASH_SIZE - 1)) == 0, "INO_HASH_SIZE must be a power of two");
_Static_assert(sizeof(struct fuse_out_header) + sizeof(struct fuse_notify_inval_inode_out) <= GHFS_NOTIFY_BYTES,
               "inval inode notify must fit");
_Static_assert(sizeof(struct fuse_out_header) + sizeof(struct fuse_notify_inval_entry_out) +
               MAX_NAME_BYTES + 1 <= GHFS_NOTIFY_BYTES,
               "inval entry notify must fit");

typedef struct Node {
    uint64_t id, refs, opens;
    ino_t ino;
    uint32_t next_free;
    int fd;
    bool dir;
    bool data_dirty;      /* Host edit observed via FSEvents; drop FOPEN_KEEP_CACHE on next OPEN */
    bool has_self_stat;   /* Last guest mutation stat for FSEvents self-echo suppression */
    uint64_t clean_epoch; /* global_dirty_epoch when node cache was last validated */
    off_t self_size;
    struct timespec self_mtime;
} Node;

typedef struct {
    uint64_t fh, node;
    size_t count;
    uint32_t *offsets; /* Byte position of each cookie, including EOF. */
    uint8_t *data;     /* Complete, aligned fuse_dirent records. */
} Listing;

typedef struct {
    uint64_t fh, node;
    unsigned access;
    int writer; /* -1 borrows the pinned node FD, kept alive by opens. */
} Handle;

static bool writable, project, noflush, quarantine, shm_mode;
static unsigned cache_ms;
static size_t cache_node_limit = CACHE_NODE_LIMIT;
static char export_path[PATH_MAX];
static Handle handles[MAX_HANDLES];
static size_t first_handle;
static Node nodes[MAX_NODES];
static uint32_t ino_table[INO_HASH_SIZE];
static uint32_t free_head;
static uint32_t next_virgin = 1;
static size_t live_nodes;
static Listing dirs[MAX_DIRS];
static dev_t device;
static uid_t owner;
static uint64_t serial = FUSE_ROOT_ID;
static dispatch_group_t group;
static dispatch_queue_t workers[GHFS_WORKERS];
static pthread_mutex_t output = PTHREAD_MUTEX_INITIALIZER;

/* Shared-memory transfer slab (data-plane only, mapped from GHFS_SHM_FD at
 * GHFS_DATA_SHM_OFF) and host-private control slab (mapped from GHFS_CTRL_FD). */
static struct ghfs_data_shm *shm;
static struct ghfs_ctrl_shm *ctrl_shm;
static uint64_t processed_host_epoch;
static uint64_t global_dirty_epoch;
static uint64_t notify_prod;

/* Legacy pipe-mode reply buffers (allocated only when !shm_mode). */
static struct ghfs_reply *pipe_reply;
static struct ghfs_reply *pipe_worker_bufs[GHFS_WORKERS];

static bool transfer(bool send, void *buf, size_t len);

#include "fsd-nodes.h"
#include "fsd-mutations.h"
#include "fsd-ops.h"

static bool transfer(bool send, void *buf, size_t len)
{
    uint8_t *p = buf;
    while (len) {
        ssize_t n = send ? write(STDOUT_FILENO, p, len) : read(STDIN_FILENO, p, len);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n <= 0) {
            return false;
        }
        p += n;
        len -= n;
    }
    return true;
}

/* Only the dispatcher touches nodes and listings. A worker owns an FD
 * and immutable arguments, even if a later RELEASE drops the last ref. */
typedef struct {
    int fd;
    uint16_t slot;
    uint8_t worker_idx;
    bool jumbo;
    uint64_t token;
    uint8_t *rep_base;
    struct fuse_read_in in;
} Job;

static void respond_pipe(struct ghfs_reply *buf, uint64_t token, int ret)
{
    buf->h = (struct fuse_out_header){
        .len = sizeof(buf->h) + (ret > 0 ? (uint32_t)ret : 0),
        .error = ret < 0 ? ret : 0, .unique = token,
    };
    pthread_mutex_lock(&output);
    if (!transfer(true, buf, buf->h.len)) {
        _exit(1);
    }
    pthread_mutex_unlock(&output);
}

static void respond_shm(uint8_t *rep_base, uint16_t slot, uint64_t token,
                        int ret, bool jumbo)
{
    struct fuse_out_header hdr = {
        .len = sizeof(hdr) + (ret > 0 ? (uint32_t)ret : 0),
        .error = ret < 0 ? ret : 0,
        .unique = token,
    };
    memcpy(rep_base, &hdr, sizeof(hdr));
    __atomic_thread_fence(__ATOMIC_RELEASE);
    struct ghfs_doorbell db = {
        .token = token,
        .len = hdr.len,
        .error = hdr.error,
        .slot = slot,
        .kind = GHFS_DB_REP,
        .flags = jumbo ? GHFS_DB_FLAG_JUMBO : 0,
    };
    pthread_mutex_lock(&output);
    if (!transfer(true, &db, sizeof(db))) {
        _exit(1);
    }
    pthread_mutex_unlock(&output);
}

static int perform(const Job *job, uint8_t *out_data)
{
    const struct fuse_read_in *in = &job->in;
    size_t done = 0;
    while (done < in->size) {
        ssize_t n = pread(job->fd, out_data + done, in->size - done,
                          in->offset + done);
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n < 0) {
            return -5;
        }
        if (n == 0) {
            break;
        }
        done += (size_t)n;
    }
    return (int)done;
}

static void respond_pipe_err(uint64_t token, int err)
{
    struct fuse_out_header h = {
        .len = sizeof(h),
        .error = err,
        .unique = token,
    };
    pthread_mutex_lock(&output);
    if (!transfer(true, &h, sizeof(h))) {
        _exit(1);
    }
    pthread_mutex_unlock(&output);
}

static void run_job_pipe(void *opaque)
{
    Job *job = opaque;
    struct ghfs_reply *buf = pipe_worker_bufs[job->worker_idx];
    if (!buf) {
        buf = malloc(sizeof(*buf));
        if (!buf) {
            close(job->fd);
            respond_pipe_err(job->token, -12);
            free(job);
            return;
        }
        pipe_worker_bufs[job->worker_idx] = buf;
    }
    int ret = perform(job, buf->data);
    close(job->fd);
    respond_pipe(buf, job->token, ret);
    free(job);
}

static void run_job_shm(void *opaque)
{
    Job *job = opaque;
    int ret = perform(job, job->rep_base + sizeof(struct fuse_out_header));
    close(job->fd);
    respond_shm(job->rep_base, job->slot, job->token, ret, job->jumbo);
    free(job);
}

static void submit_pipe(const struct ghfs_request *r)
{
    const struct fuse_in_header *h = &r->h;
    size_t len = h->len - sizeof(*h);
    if (h->opcode == FUSE_INIT || h->opcode == FUSE_DESTROY) {
        dispatch_group_wait(group, DISPATCH_TIME_FOREVER);
    }
    if (h->opcode != FUSE_READ) {
        respond_pipe(pipe_reply, h->unique,
                     request(h, r->args, len, pipe_reply->data, MAX_READ));
        return;
    }
    Node *node = find_node(h->nodeid);
    if (!node) {
        respond_pipe(pipe_reply, h->unique, -2);
        return;
    }
    Job job = { .token = h->unique, .worker_idx = (uint8_t)(h->unique % GHFS_WORKERS) };
    if (len < sizeof(job.in) || node->dir || !node->opens) {
        respond_pipe(pipe_reply, h->unique, -22);
        return;
    }
    memcpy(&job.in, r->args, sizeof(job.in));
    Handle *f = handle(node, job.in.fh);
    if (!f || f->access == 1) {
        respond_pipe(pipe_reply, h->unique, -9);
        return;
    }
    if (job.in.size > MAX_READ || job.in.offset > (uint64_t)INT64_MAX - job.in.size) {
        respond_pipe(pipe_reply, h->unique, -22);
        return;
    }
    job.fd = handle_fd(node, f);
    if (job.in.size <= 64 * 1024) {
        respond_pipe(pipe_reply, h->unique, perform(&job, pipe_reply->data));
        return;
    }
    Job *copy = malloc(sizeof(job));
    if (!copy) {
        respond_pipe(pipe_reply, h->unique, -12);
        return;
    }
    *copy = job;
    copy->fd = dup(job.fd);
    if (copy->fd < 0) {
        free(copy);
        respond_pipe(pipe_reply, h->unique, -24);
        return;
    }
    dispatch_group_async_f(group, workers[copy->worker_idx], copy, run_job_pipe);
}

/* Copy a bounded guest FUSE request out of guest-writable SHM exactly once
 * using atomic relaxed loads so the compiler cannot re-read from SHM. */
static void snapshot_from_guest(void *dst, const void *src, size_t len)
{
    uint8_t *d = dst;
    const uint8_t *s = src;
    size_t i = 0;
    if (((uintptr_t)d & 7u) == 0 && ((uintptr_t)s & 7u) == 0) {
        for (; i + sizeof(uint64_t) <= len; i += sizeof(uint64_t)) {
            uint64_t v;
            __atomic_load((const uint64_t *)(s + i), &v, __ATOMIC_RELAXED);
            memcpy(d + i, &v, sizeof(v));
        }
    }
    for (; i < len; i++) {
        __atomic_load(s + i, d + i, __ATOMIC_RELAXED);
    }
}

static void submit_shm(const struct ghfs_doorbell *db)
{
    if (db->slot >= FS_DEPTH) {
        _exit(1);
    }
    uint16_t slot = db->slot;
    bool jumbo = (db->flags & GHFS_DB_FLAG_JUMBO) != 0;
    uint8_t *slot_base = shm->slots[slot].data;
    uint8_t *rep_base = jumbo ? shm->jumbo : slot_base;
    size_t rep_max_data = jumbo ? MAX_READ : GHFS_SLOT_MAX_READ;

    if (db->len < sizeof(struct fuse_in_header) ||
        db->len > sizeof(struct ghfs_request)) {
        respond_shm(rep_base, slot, db->token, -22, jumbo);
        return;
    }

    /* Single bounded snapshot copy from guest-writable SHM into private memory
     * before any header/payload validation or filesystem operation. */
    static struct ghfs_request local_req;
    __atomic_thread_fence(__ATOMIC_ACQUIRE);
    snapshot_from_guest(&local_req, slot_base, db->len);

#ifdef GHFS_TEST_POISON_SLOT
    memset(slot_base, 0xFF, GHFS_SLOT_BYTES);
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
#endif

    const struct fuse_in_header *h = &local_req.h;
    if (h->len != db->len) {
        respond_shm(rep_base, slot, db->token, -22, jumbo);
        return;
    }
    bool is_forget_op = (h->opcode == FUSE_FORGET || h->opcode == FUSE_BATCH_FORGET);
    if ((db->flags & GHFS_DB_FLAG_FORGET) && !is_forget_op) {
        respond_shm(rep_base, slot, db->token, -22, jumbo);
        return;
    }
    size_t len = h->len - sizeof(*h);
    const void *arg = local_req.args;

    if (h->opcode == FUSE_INIT || h->opcode == FUSE_DESTROY) {
        dispatch_group_wait(group, DISPATCH_TIME_FOREVER);
    }
    if (h->opcode != FUSE_READ) {
        int ret = request(h, arg, len, rep_base + sizeof(struct fuse_out_header), rep_max_data);
        respond_shm(rep_base, slot, db->token, ret, jumbo);
        return;
    }
    Node *node = find_node(h->nodeid);
    if (!node) {
        respond_shm(rep_base, slot, db->token, -2, jumbo);
        return;
    }
    Job job = {
        .slot = slot,
        .worker_idx = (uint8_t)(slot % GHFS_WORKERS),
        .jumbo = jumbo,
        .token = db->token,
        .rep_base = rep_base,
    };
    if (len < sizeof(job.in) || node->dir || !node->opens) {
        respond_shm(rep_base, slot, db->token, -22, jumbo);
        return;
    }
    memcpy(&job.in, arg, sizeof(job.in));
    Handle *f = handle(node, job.in.fh);
    if (!f || f->access == 1) {
        respond_shm(rep_base, slot, db->token, -9, jumbo);
        return;
    }
    if (job.in.size > rep_max_data || job.in.size > MAX_READ ||
        job.in.offset > (uint64_t)INT64_MAX - job.in.size) {
        respond_shm(rep_base, slot, db->token, -22, jumbo);
        return;
    }
    job.fd = handle_fd(node, f);
    if (job.in.size <= 64 * 1024) {
        int ret = perform(&job, rep_base + sizeof(struct fuse_out_header));
        respond_shm(rep_base, slot, db->token, ret, jumbo);
        return;
    }
    Job *copy = malloc(sizeof(job));
    if (!copy) {
        respond_shm(rep_base, slot, db->token, -12, jumbo);
        return;
    }
    *copy = job;
    copy->fd = dup(job.fd);
    if (copy->fd < 0) {
        free(copy);
        respond_shm(rep_base, slot, db->token, -24, jumbo);
        return;
    }
    dispatch_group_async_f(group, workers[copy->worker_idx], copy, run_job_shm);
}

static int run_pipe_loop(void)
{
    pipe_reply = malloc(sizeof(*pipe_reply));
    struct ghfs_request *r = malloc(sizeof(*r));
    if (!pipe_reply || !r) {
        return 1;
    }
    uint8_t *bytes = (uint8_t *)r;
    size_t used = 0;
    for (;;) {
        while (used < sizeof(r->h)) {
            ssize_t n = read(STDIN_FILENO, bytes + used, 8192 - used);
            if (n < 0 && errno == EINTR) {
                continue;
            }
            if (n <= 0) {
                dispatch_group_wait(group, DISPATCH_TIME_FOREVER);
                return n == 0 && !used ? 0 : 1;
            }
            used += (size_t)n;
        }
        size_t len = r->h.len;
        if (len < sizeof(r->h) || len > sizeof(*r)) {
            return 1;
        }
        if (used < len) {
            if (!transfer(false, bytes + used, len - used)) {
                return 1;
            }
            used = len;
        }
        submit_pipe(r);
        used -= len;
        if (used) {
            memmove(bytes, bytes + len, used);
        }
    }
}

static int run_shm_loop(void)
{
    uint8_t buf[FS_DEPTH * 2 * sizeof(struct ghfs_doorbell)];
    size_t used = 0;
    for (;;) {
        while (used < sizeof(struct ghfs_doorbell)) {
            ssize_t n = read(STDIN_FILENO, buf + used, sizeof(buf) - used);
            if (n < 0 && errno == EINTR) {
                continue;
            }
            if (n <= 0) {
                dispatch_group_wait(group, DISPATCH_TIME_FOREVER);
                return n == 0 && !used ? 0 : 1;
            }
            used += (size_t)n;
        }
        size_t pos = 0;
        while (used - pos >= sizeof(struct ghfs_doorbell)) {
            struct ghfs_doorbell db;
            memcpy(&db, buf + pos, sizeof(db));
            pos += sizeof(db);
            if (db.kind == GHFS_DB_REQ) {
                submit_shm(&db);
            } else if (db.kind == GHFS_DB_INVAL) {
                handle_inval(&db);
            } else {
                return 1;
            }
        }
        used -= pos;
        if (used) {
            memmove(buf, buf + pos, used);
        }
    }
}

int main(int argc, char **argv)
{
    int argi = 1;
    if (argc > 1 && !strcmp(argv[1], "--shm")) {
        shm_mode = true;
        argi = 2;
    }
    int rem = argc - argi;
    if ((rem != 2 && rem != 3) || argv[argi + 1][0] != '/' || !argv[argi + 1][1] ||
        !service_pipes(shm_mode)) {
        return 1;
    }
    const char *mode_arg = argv[argi];
    const char *path_arg = argv[argi + 1];
    if (rem == 3) {
        const char *cache_arg = argv[argi + 2];
        if (!cache_arg[0] || cache_arg[strspn(cache_arg, "0123456789")]) {
            return 1;
        }
        errno = 0;
        unsigned long ms = strtoul(cache_arg, NULL, 10);
        if (errno || ms > GHFS_MAX_CACHE_MS) {
            return 1;
        }
        cache_ms = (unsigned)ms;
    }
    umask(0077);
    quarantine = !strcmp(mode_arg, "--sandbox-quarantine-rw") ||
                 !strcmp(mode_arg, "--sandbox-project-quarantine-rw");
    project = !strcmp(mode_arg, "--sandbox-project") || !strcmp(mode_arg, "--sandbox-project-rw") ||
              !strcmp(mode_arg, "--sandbox-project-quarantine-rw");
    writable = quarantine || !strcmp(mode_arg, "--sandbox-rw") || !strcmp(mode_arg, "--sandbox-project-rw");
    if (!project && !writable && strcmp(mode_arg, "--sandbox")) {
        return 1;
    }

    /* Map the host-private control SHM (GHFS_CTRL_FD) and the data-plane tail
     * [GHFS_DATA_SHM_OFF .. sizeof(struct ghfs_shm)) of the transfer slab
     * (GHFS_SHM_FD), then close both descriptors BEFORE entering the Seatbelt
     * sandbox. Control metadata and invalidation paths are read exclusively
     * from host-private ctrl_shm, never from guest-writable BAR-4 memory. */
    if (shm_mode) {
        struct stat shm_st, ctrl_st;
        if (fstat(GHFS_SHM_FD, &shm_st) != 0 ||
            shm_st.st_size < (off_t)sizeof(struct ghfs_shm) ||
            fstat(GHFS_CTRL_FD, &ctrl_st) != 0 ||
            ctrl_st.st_size < (off_t)sizeof(struct ghfs_ctrl_shm)) {
            return 1;
        }
        void *ctrl_mapped = mmap(NULL, sizeof(struct ghfs_ctrl_shm),
                                 PROT_READ | PROT_WRITE, MAP_SHARED,
                                 GHFS_CTRL_FD, 0);
        if (ctrl_mapped == MAP_FAILED) {
            return 1;
        }
        void *data_mapped = mmap(NULL, sizeof(struct ghfs_data_shm),
                                 PROT_READ | PROT_WRITE, MAP_SHARED,
                                 GHFS_SHM_FD, GHFS_DATA_SHM_OFF);
        if (data_mapped == MAP_FAILED) {
            return 1;
        }
        if (close(GHFS_SHM_FD) != 0 || close(GHFS_CTRL_FD) != 0) {
            return 1;
        }
        ctrl_shm = ctrl_mapped;
        shm = data_mapped;
        if (ctrl_shm->hdr.magic != GHFS_SHM_MAGIC ||
            ctrl_shm->hdr.version != GHFS_SHM_VERSION ||
            ctrl_shm->hdr.depth != FS_DEPTH ||
            ctrl_shm->hdr.slot_bytes != GHFS_SLOT_BYTES ||
            ctrl_shm->hdr.jumbo_bytes != GHFS_JUMBO_BYTES) {
            return 1;
        }
    }

    /* GUI launches can inherit a 256-FD soft limit. One live lookup pins
     * one descriptor, even when the file is closed in the guest. Raise the
     * limit to cover MAX_NODES plus handles and bound the cache limit if the
     * OS enforces a lower ceiling. */
    struct rlimit limit;
    if (!getrlimit(RLIMIT_NOFILE, &limit)) {
        if (limit.rlim_cur < GHFS_NOFILE_TARGET) {
            static const rlim_t tries[] = { GHFS_NOFILE_TARGET, 16384, 10240, 4096 };
            for (size_t i = 0; i < sizeof(tries) / sizeof(*tries); i++) {
                rlim_t target = limit.rlim_max < tries[i] ? limit.rlim_max : tries[i];
                if (target <= limit.rlim_cur) {
                    break;
                }
                struct rlimit next = { .rlim_cur = target, .rlim_max = limit.rlim_max };
                if (!setrlimit(RLIMIT_NOFILE, &next)) {
                    limit = next;
                    break;
                }
            }
        }
        if (limit.rlim_cur < GHFS_NOFILE_TARGET) {
            size_t avail = limit.rlim_cur > GHFS_NOFILE_RESERVE
                           ? (size_t)(limit.rlim_cur - GHFS_NOFILE_RESERVE) : 0;
            size_t bounded = avail * 3 / 4;
            if (bounded < cache_node_limit) {
                cache_node_limit = bounded;
            }
        }
    }
    signal(SIGPIPE, SIG_IGN);
    struct stat st;
    int fd = open_exact(path_arg, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (fd < 0 || fstat(fd, &st) || st.st_uid != getuid()) {
        return 1;
    }
    int devnull = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (devnull < 0) {
        return 1;
    }
    if (!sandbox_export(fd, writable, project, quarantine, export_path)) {
        fprintf(stderr, "guesthouse-fsd: cannot sandbox the shared folder\n");
        return 1;
    }
    if (dup2(devnull, STDERR_FILENO) < 0 || close(devnull)) {
        return 1;
    }
    nodes[0] = (Node){ .id = FUSE_ROOT_ID, .ino = st.st_ino, .fd = fd, .dir = true };
    device = st.st_dev;
    /* The helper never changes credentials. Compare each fresh stat
     * against the owner verified at startup. */
    owner = st.st_uid;
    group = dispatch_group_create();
    for (unsigned i = 0; i < GHFS_WORKERS; i++) {
        workers[i] = dispatch_queue_create("guesthouse-fsd.io", DISPATCH_QUEUE_SERIAL);
    }
    return shm_mode ? run_shm_loop() : run_pipe_loop();
}
