/* SPDX-License-Identifier: GPL-2.0-or-later */
/* Pinned node table, path and attribute policy, directory snapshots, and file handles. */
#pragma once

static inline uint32_t hash_ino(ino_t ino)
{
    uint64_t x = (uint64_t)ino;
    x ^= x >> 30;
    x *= 0xbf58476d1ce4e5b9ULL;
    x ^= x >> 27;
    x *= 0x94d049bb133111ebULL;
    x ^= x >> 31;
    return (uint32_t)x;
}

static Node *ino_table_find(ino_t ino)
{
    uint32_t idx = hash_ino(ino) & INO_HASH_MASK;
    while (ino_table[idx]) {
        Node *n = &nodes[ino_table[idx]];
        if (n->ino == ino) {
            return n;
        }
        idx = (idx + 1) & INO_HASH_MASK;
    }
    return NULL;
}

static void ino_table_insert(uint32_t slot, ino_t ino)
{
    uint32_t idx = hash_ino(ino) & INO_HASH_MASK;
    while (ino_table[idx]) {
        idx = (idx + 1) & INO_HASH_MASK;
    }
    ino_table[idx] = slot;
}

/* Tombstone-free backward-shift deletion keeps probe chains short under churn. */
static void ino_table_remove(uint32_t slot, ino_t ino)
{
    uint32_t idx = hash_ino(ino) & INO_HASH_MASK;
    while (ino_table[idx] && ino_table[idx] != slot) {
        idx = (idx + 1) & INO_HASH_MASK;
    }
    if (!ino_table[idx]) {
        return;
    }
    uint32_t hole = idx;
    for (;;) {
        idx = (idx + 1) & INO_HASH_MASK;
        uint32_t next_slot = ino_table[idx];
        if (!next_slot) {
            ino_table[hole] = 0;
            return;
        }
        uint32_t natural = hash_ino(nodes[next_slot].ino) & INO_HASH_MASK;
        if (((hole - natural) & INO_HASH_MASK) < ((idx - natural) & INO_HASH_MASK)) {
            ino_table[hole] = next_slot;
            hole = idx;
        }
    }
}

static Node *find_node(uint64_t id)
{
    /* A reused slot must never accept its previous ID. */
    Node *n = id == FUSE_ROOT_ID ? nodes : &nodes[id & (MAX_NODES - 1)];
    return id && n->id == id ? n : NULL;
}

/* All pinned children are on the export device. Only identity is indexed,
 * never names or attributes, which can change between requests. */
static void pin_node(Node *n, int fd, const struct stat *st)
{
    uint32_t slot = (uint32_t)(n - nodes);
    if (free_head == slot) {
        free_head = n->next_free;
    } else if (next_virgin == slot) {
        next_virgin++;
    }
    *n = (Node){
        .id = ++serial * MAX_NODES + slot,
        .ino = st->st_ino,
        .fd = fd,
        .dir = S_ISDIR(st->st_mode),
        .clean_epoch = global_dirty_epoch,
    };
    ino_table_insert(slot, st->st_ino);
    live_nodes++;
}

static void forget(Node *n, uint64_t count)
{
    if (!n || n == nodes) {
        return;
    }
    n->refs = count < n->refs ? n->refs - count : 0;
    if (!n->refs && !n->opens) {
        uint32_t slot = (uint32_t)(n - nodes);
        ino_table_remove(slot, n->ino);
        close(n->fd);
        n->id = 0;
        n->next_free = free_head;
        free_head = slot;
        live_nodes--;
    }
}

static void clear_listing(Listing *s)
{
    free(s->data);
    free(s->offsets);
    *s = (Listing){0};
}

static void reset_nodes(void)
{
    for (size_t i = 0; i < MAX_HANDLES; i++) {
        if (handles[i].fh) {
            if (handles[i].writer >= 0) {
                close(handles[i].writer);
            }
            handles[i].fh = 0;
        }
    }
    for (size_t i = 0; i < MAX_DIRS; i++) {
        clear_listing(&dirs[i]);
    }
    for (uint32_t i = 1; i < next_virgin; i++) {
        if (nodes[i].id) {
            close(nodes[i].fd);
            nodes[i].id = 0;
        }
    }
    if (live_nodes) {
        memset(ino_table, 0, sizeof(ino_table));
        live_nodes = 0;
    }
    free_head = 0;
    next_virgin = 1;
    first_handle = 0;
    nodes[0].opens = 0;
    nodes[0].data_dirty = false;
    nodes[0].has_self_stat = false;
    nodes[0].clean_epoch = global_dirty_epoch;
}

static void record_guest_write(Node *node, int fd)
{
    if (!shm_mode || !cache_ms || !node) {
        return;
    }
    struct stat st;
    if (!fstat(fd, &st)) {
        node->self_size = st.st_size;
        node->self_mtime = st.st_mtimespec;
        node->has_self_stat = true;
    }
}

/* Decode one UTF-8 scalar value from [*p, end), advancing *p by at least 1 byte.
 * Malformed byte sequences yield U+FFFD without reading past end. */
static uint32_t decode_utf8_step(const uint8_t **p, const uint8_t *end)
{
    const uint8_t *s = *p;
    uint8_t b0 = s[0];
    if (b0 < 0x80u) {
        *p = s + 1;
        return b0;
    }
    if ((b0 & 0xE0u) == 0xC0u && s + 2 <= end && (s[1] & 0xC0u) == 0x80u) {
        uint32_t cp = ((uint32_t)(b0 & 0x1Fu) << 6) | (uint32_t)(s[1] & 0x3Fu);
        *p = s + 2;
        return cp >= 0x80u ? cp : 0xFFFDu;
    }
    if ((b0 & 0xF0u) == 0xE0u && s + 3 <= end &&
        (s[1] & 0xC0u) == 0x80u && (s[2] & 0xC0u) == 0x80u) {
        uint32_t cp = ((uint32_t)(b0 & 0x0Fu) << 12) |
                      ((uint32_t)(s[1] & 0x3Fu) << 6) |
                      (uint32_t)(s[2] & 0x3Fu);
        *p = s + 3;
        return (cp >= 0x800u && !(cp >= 0xD800u && cp <= 0xDFFFu)) ? cp : 0xFFFDu;
    }
    if ((b0 & 0xF8u) == 0xF0u && s + 4 <= end &&
        (s[1] & 0xC0u) == 0x80u && (s[2] & 0xC0u) == 0x80u &&
        (s[3] & 0xC0u) == 0x80u) {
        uint32_t cp = ((uint32_t)(b0 & 0x07u) << 18) |
                      ((uint32_t)(s[1] & 0x3Fu) << 12) |
                      ((uint32_t)(s[2] & 0x3Fu) << 6) |
                      (uint32_t)(s[3] & 0x3Fu);
        *p = s + 4;
        return (cp >= 0x10000u && cp <= 0x10FFFFu) ? cp : 0xFFFDu;
    }
    *p = s + 1;
    return 0xFFFDu;
}

/* Code points ignored by HFS+ FastUnicodeCompare (CVE-2014-9390) plus
 * Unicode default-ignorable / zero-width / format characters (soft hyphen
 * U+00AD, ZWNJ/ZWJ U+200C/U+200D, BiDi controls, BOM U+FEFF, etc.). */
static bool is_ignorable_codepoint(uint32_t cp)
{
    return cp == 0x00ADu ||
           cp == 0x034Fu ||
           cp == 0x061Cu ||
           (cp >= 0x115Fu && cp <= 0x1160u) ||
           (cp >= 0x17B4u && cp <= 0x17B5u) ||
           (cp >= 0x180Bu && cp <= 0x180Fu) ||
           (cp >= 0x200Bu && cp <= 0x200Fu) ||
           (cp >= 0x202Au && cp <= 0x202Eu) ||
           (cp >= 0x2060u && cp <= 0x206Fu) ||
           (cp >= 0xFE00u && cp <= 0xFE0Fu) ||
           cp == 0xFEFFu ||
           cp == 0xFFA0u ||
           (cp >= 0xFFF0u && cp <= 0xFFFFu) ||
           (cp >= 0xE0000u && cp <= 0xE0FFFu);
}

/* The project option exposes dot names, never relative traversal.
 * Reject HFS+/Unicode default-ignorable code points when project is off so
 * names like "\u200c.env" cannot alias hidden dotfiles, and always reject
 * names that collapse to "", "." or ".." after stripping ignorables. */
static bool visible_n(const char *name, size_t n)
{
    if (!n) {
        return false;
    }
    const uint8_t *p = (const uint8_t *)name;
    const uint8_t *end = p + n;
    size_t non_ign = 0;
    uint32_t first = 0;
    bool all_dots = true;

    while (p < end) {
        uint32_t cp = decode_utf8_step(&p, end);
        if (is_ignorable_codepoint(cp)) {
            if (!project) {
                return false;
            }
            continue;
        }
        if (non_ign == 0) {
            first = cp;
        }
        if (cp != '.') {
            all_dots = false;
        }
        non_ign++;
    }
    if (non_ign == 0 || (all_dots && (non_ign == 1 || non_ign == 2))) {
        return false;
    }
    if (!project && (name[0] == '.' || first == '.')) {
        return false;
    }
    return true;
}

static bool visible(const char *name)
{
    return visible_n(name, strlen(name));
}

static bool path_components_visible(const char *rel)
{
    const char *p = rel;
    while (*p) {
        const char *slash = strchr(p, '/');
        size_t clen = slash ? (size_t)(slash - p) : strlen(p);
        if (!visible_n(p, clen)) {
            return false;
        }
        if (!slash) {
            break;
        }
        p = slash + 1;
    }
    return true;
}

/* A descriptor may outlive a move, even across the sandbox boundary.
 * Only accept visible descendants of the original, still pinned root. */
static bool fd_current_path(int fd, bool is_root, char path[PATH_MAX])
{
    char root[PATH_MAX];
    if (!fd_path(fd, path)) {
        return false;
    }
    if (is_root) {
        return !strcmp(path, export_path);
    }
    size_t len = strlen(export_path);
    return !strncmp(path, export_path, len) && path[len] == '/' &&
           path_components_visible(path + len + 1) &&
           fd_path(nodes->fd, root) && !strcmp(root, export_path);
}

static bool current_path(Node *n, char path[PATH_MAX])
{
    return fd_current_path(n->fd, n == nodes, path);
}

static bool inside(Node *parent)
{
    char path[PATH_MAX];
    struct stat st;
    return parent && parent->dir && current_path(parent, path) &&
           !fstat(parent->fd, &st) && st.st_uid == owner && st.st_dev == device;
}

static bool allowed(const struct stat *st)
{
    return st->st_dev == device && st->st_uid == owner &&
        (S_ISDIR(st->st_mode) || (S_ISREG(st->st_mode) && st->st_nlink == 1));
}

/* Peek the next free node slot in O(1); pin_node() consumes it on success. */
static Node *free_node(void)
{
    if (free_head) {
        return &nodes[free_head];
    }
    return next_virgin < MAX_NODES ? &nodes[next_virgin] : NULL;
}

static int lookup(Node *parent, const char *name, Node **result, struct stat *st)
{
    if (!visible(name) || strchr(name, '/') || !inside(parent) ||
        fstatat(parent->fd, name, st, AT_SYMLINK_NOFOLLOW) || !allowed(st)) {
        return -2;
    }
    ino_t ino = st->st_ino;
    Node *existing = ino_table_find(ino);
    if (existing) {
        char path[PATH_MAX];
        if (existing->dir != (bool)S_ISDIR(st->st_mode) || !current_path(existing, path)) {
            return -2;
        }
        *result = existing;
        return 0;
    }
    Node *slot = free_node();
    if (!slot) {
        return -24;
    }
    int fd = openat(parent->fd, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        return errno == EMFILE ? -24 : -2;
    }
    char path[PATH_MAX];
    if (fstat(fd, st) || st->st_ino != ino || !allowed(st) ||
        !inside(parent) || !fd_current_path(fd, false, path)) {
        close(fd);
        return -2;
    }
    pin_node(slot, fd, st);
    *result = slot;
    return 0;
}

static int set_project_mode(int fd, unsigned mode)
{
    uint8_t owner_bits = (mode >> 6) & 7;
    return set_xattr(fd, GHFS_MODE, &owner_bits, sizeof(owner_bits));
}

static void fill_attributes(Node *n, const struct stat *st, struct fuse_attr *a)
{
    /* Existing Mac files keep presenting their owner bits until the guest
     * chooses a mode. Guest chmod never changes the real Mac permissions. */
    unsigned mode = project ? st->st_mode & 0700 : n->dir ? 0777 : 0666;
    uint8_t bits;
    if (project && n != nodes && get_xattr(n->fd, GHFS_MODE, &bits, 1) == 1 &&
        bits <= 7 && (bits & 4) && (!n->dir || (bits & 1))) {
        mode = (unsigned)bits << 6;
    }
    if (!writable) {
        mode &= ~0222u;
    }
    *a = (struct fuse_attr) {
        .ino = n->ino, .size = st->st_size, .blocks = st->st_blocks,
        .mode = (n->dir ? S_IFDIR : S_IFREG) | mode,
        .uid = project ? 1000 : 0, .gid = project ? 1000 : 0,
        .nlink = n->dir ? 2 : 1, .blksize = 4096,
        .atime = st->st_atimespec.tv_sec, .atimensec = st->st_atimespec.tv_nsec,
        .mtime = st->st_mtimespec.tv_sec, .mtimensec = st->st_mtimespec.tv_nsec,
        .ctime = st->st_ctimespec.tv_sec, .ctimensec = st->st_ctimespec.tv_nsec,
    };
}

static bool attributes(Node *n, struct fuse_attr *a)
{
    struct stat st;
    if (fstat(n->fd, &st)) {
        return false;
    }
    fill_attributes(n, &st, a);
    return true;
}

static void attr_timeout(Node *n, uint64_t *sec, uint32_t *nsec)
{
    unsigned ms = (n == nodes || live_nodes < cache_node_limit) ? cache_ms : 0;
    *sec = ms / 1000;
    *nsec = (ms % 1000) * 1000000;
}

static struct fuse_entry_out entry_for(Node *n, const struct stat *st)
{
    struct fuse_entry_out out = { .nodeid = n->id, .generation = 1 };
    attr_timeout(n, &out.attr_valid, &out.attr_valid_nsec);
    out.entry_valid = out.attr_valid;
    out.entry_valid_nsec = out.attr_valid_nsec;
    fill_attributes(n, st, &out.attr);
    n->refs++;
    return out;
}

/* Directory and file handles share a sequence, each with a slot index.
 * The full ID and the owning node are checked on every use. */
static uint64_t next_handle(size_t slot)
{
    _Static_assert(MAX_DIRS <= MAX_HANDLES, "directory index must fit");
    return ++serial * MAX_HANDLES + slot;
}

static Listing *listing(Node *n, uint64_t fh)
{
    size_t i = fh % MAX_HANDLES;
    return fh && i < MAX_DIRS && dirs[i].fh == fh && dirs[i].node == n->id
           ? &dirs[i] : NULL;
}

/* Freeze the order for this one open stream. Cookies are entry indices. */
static int snapshot(Node *n, uint64_t *fh)
{
    size_t i = 0;
    while (i < MAX_DIRS && dirs[i].fh) {
        i++;
    }
    if (i == MAX_DIRS || !inside(n)) {
        return i == MAX_DIRS ? -24 : -2;
    }
    int fd = openat(n->fd, ".", O_DIRECTORY | O_RDONLY | O_CLOEXEC);
    DIR *dir = fd < 0 ? NULL : fdopendir(fd);
    if (!dir) {
        if (fd >= 0) {
            close(fd);
        }
        return -5;
    }
    Listing s = {0};
    size_t cap = 0, bytes = 0, used = 0;
    _Static_assert(MAX_LISTING_BYTES <= UINT32_MAX, "snapshot offsets must fit");
    int error = 0;
    for (;;) {
        errno = 0;
        struct dirent *d = readdir(dir);
        if (!d) {
            error = errno ? -5 : 0;
            break;
        }
        const char *name = d->d_name;
        struct stat st;
        bool dot = !strcmp(name, ".") || !strcmp(name, "..");
        if (entry_namelen(d) > MAX_NAME_BYTES || (!dot && !visible(name))) {
            continue;
        }
        if (!dot && (fstatat(n->fd, name, &st, AT_SYMLINK_NOFOLLOW) || !allowed(&st))) {
            continue;
        }
        if (s.count == MAX_ENTRIES) {
            error = -75;
            break;
        }
        if (s.count == cap) {
            cap = cap ? cap * 2 : 32;
            uint32_t *grown = realloc(s.offsets, (cap + 1) * sizeof(*grown));
            if (!grown) {
                error = -12;
                break;
            }
            s.offsets = grown;
            s.offsets[0] = 0;
        }
        size_t size = FUSE_DIRENT_ALIGN(FUSE_NAME_OFFSET + entry_namelen(d));
        if (used + size > bytes) {
            bytes = bytes ? bytes * 2 : 1024;
            if (bytes < used + size) {
                bytes = used + size;
            }
            if (bytes > MAX_LISTING_BYTES) {
                bytes = MAX_LISTING_BYTES;
            }
            uint8_t *grown = realloc(s.data, bytes);
            if (!grown) {
                error = -12;
                break;
            }
            s.data = grown;
        }
        struct fuse_dirent *entry = (void *)(s.data + used);
        memset(entry, 0, size);
        entry->ino = dot ? (!strcmp(name, ".") ? n->ino : 0) : st.st_ino;
        entry->off = ++s.count;
        entry->type = dot || S_ISDIR(st.st_mode) ? DT_DIR : DT_REG;
        entry->namelen = entry_namelen(d);
        memcpy(entry->name, name, entry_namelen(d));
        used += size;
        s.offsets[s.count] = used;
    }
    closedir(dir);
    if (!error && !inside(n)) {
        error = -2;
    }
    if (error) {
        clear_listing(&s);
        return error;
    }
    s.fh = next_handle(i);
    *fh = s.fh;
    s.node = n->id;
    dirs[i] = s;
    return 0;
}

static int list_dir(Node *n, const struct fuse_read_in *in, uint8_t *out_data,
                    size_t max_data)
{
    uint64_t fh = in->fh;
    uint64_t offset = in->offset;
    uint32_t req_size = in->size;
    if (req_size > max_data) {
        return -22;
    }
    Listing *s = listing(n, fh);
    if (!s || offset > s->count) {
        return -22;
    }
    if (offset == s->count) {
        return 0;
    }
    uint32_t start = s->offsets[offset];
    size_t end = offset;
    while (end < s->count && s->offsets[end + 1] - start <= req_size) {
        end++;
    }
    size_t size = s->offsets[end] - start;
    memcpy(out_data, s->data + start, size);
    return (int)size;
}

/* Translate Darwin errors to Linux wire values. */
static int file_error(void)
{
    switch (errno) {
    case ENOENT: return -2;
    case EACCES: case EPERM: return -13;
    case EEXIST: return -17;
    case ENOTDIR: return -20;
    case EISDIR: return -21;
    case EINVAL: return -22;
    case EMFILE: return -24;
    case EFBIG: return -27;
    case ENOSPC: return -28;
    case EROFS: return -30;
    case ENAMETOOLONG: return -36;
    case ENOTEMPTY: return -39;
    default: return -5;
    }
}

static Handle *handle(Node *node, uint64_t fh)
{
    Handle *f = &handles[fh % MAX_HANDLES];
    return fh && f->fh == fh && f->node == node->id ? f : NULL;
}

static int handle_fd(Node *node, Handle *f)
{
    return f->writer >= 0 ? f->writer : node->fd;
}

static Handle *free_handle(void)
{
    while (first_handle < MAX_HANDLES && handles[first_handle].fh) {
        first_handle++;
    }
    return first_handle < MAX_HANDLES ? &handles[first_handle] : NULL;
}

static bool same_file(Node *n, int fd)
{
    struct stat st;
    return !fstat(fd, &st) && S_ISREG(st.st_mode) && allowed(&st) && st.st_ino == n->ino;
}

static bool valid_stat(Node *n, const struct stat *st)
{
    char path[PATH_MAX];
    if (!current_path(n, path) || st->st_dev != device ||
        st->st_uid != owner || st->st_ino != n->ino) {
        return false;
    }
    return n->dir ? S_ISDIR(st->st_mode) : (S_ISREG(st->st_mode) && st->st_nlink == 1);
}

static int open_reader(Node *n)
{
    char path[PATH_MAX];
    if (!current_path(n, path) || !same_file(n, n->fd)) {
        return -2;
    }
    return n->fd;
}

static int mark_guest_file(int fd)
{
    if (!quarantine) {
        return 0;
    }
    char mark[64];
    int len = snprintf(mark, sizeof(mark), "0083;%08llx;Guesthouse;", (unsigned long long)time(NULL));
    return set_xattr(fd, GHFS_QUARANTINE, mark, len);
}

/* Never truncate on open(2). Reopen the current path without symlinks,
 * then match the pinned inode before modifying any data. */
static int open_writer(Node *n)
{
    char path[PATH_MAX];
    if (!current_path(n, path) || !same_file(n, n->fd)) {
        return -13;
    }
    int fd = open_exact(path, O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        return file_error();
    }
    if (!same_file(n, fd) || mark_guest_file(fd)) {
        close(fd);
        return -13;
    }
    return fd;
}

static int resize_file(Node *node, int fd, uint64_t size)
{
    char path[PATH_MAX];
    if (size > INT64_MAX) {
        return -27;
    }
    if (!current_path(node, path) || !same_file(node, fd)) {
        return -13;
    }
    return ftruncate(fd, size) ? file_error() : 0;
}

static void bind_handle(Handle *f, Node *node, unsigned access, int fd,
                        bool truncated, struct fuse_open_out *out)
{
    *f = (Handle){ .fh = next_handle(f - handles), .node = node->id, .access = access,
                   .writer = fd == node->fd ? -1 : fd };
    out->fh = f->fh;
    if (shm_mode && cache_ms > 0) {
        /* Host FSEvents invalidation is active: drop FOPEN_DIRECT_IO so Linux
         * serves warm reads from the guest page cache while writes remain
         * write-through (FUSE_WRITEBACK_CACHE is not set). Keep cached pages
         * only when the node is clean and no host FSEvent is pending. */
        uint64_t host_epoch = __atomic_load_n(&ctrl_shm->hdr.host_epoch, __ATOMIC_ACQUIRE);
        bool clean = !truncated && !node->data_dirty &&
                     node->clean_epoch == global_dirty_epoch &&
                     host_epoch == processed_host_epoch;
        out->open_flags = clean ? FOPEN_KEEP_CACHE : 0;
        if (!clean && host_epoch == processed_host_epoch) {
            node->data_dirty = false;
            node->clean_epoch = global_dirty_epoch;
        }
    } else {
        out->open_flags = writable ? FOPEN_DIRECT_IO : 0;
    }
    /* Writes complete synchronously. Explicit fsync still reaches the host. */
    if (noflush) {
        out->open_flags |= FOPEN_NOFLUSH;
    }
    node->opens++;
}

/* Guest flags have Linux values. All file I/O is positioned. */
static int open_file(Node *node, unsigned flags, struct fuse_open_out *out)
{
    unsigned access = flags & 3;
    bool truncate = flags & 01000;
    if (!writable && (access || truncate)) {
        return -30;
    }
    if (access == 3 || (!access && truncate)) {
        return -22;
    }
    Handle *f = free_handle();
    if (!f) {
        return -24;
    }
    int fd = access ? open_writer(node) : open_reader(node);
    if (fd < 0) {
        return fd;
    }
    if (truncate) {
        int err = resize_file(node, fd, 0);
        if (err) {
            close(fd);
            return err;
        }
        record_guest_write(node, fd);
    }
    bind_handle(f, node, access, fd, truncate, out);
    return 0;
}
