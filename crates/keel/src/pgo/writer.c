enum { relaxed = 0, eintr = 4, max_path_len = 4096 };

extern int atexit(void (*callback)(void));
extern int *PROFILE_ERRNO_FN(void);
extern int mkstemp(char *path);
extern long write(int fd, const void *data, unsigned long size);
extern int close(int fd);
extern int unlink(const char *path);

extern const char KEEL_PGO_path[];
extern const unsigned char KEEL_PGO_header[];
extern unsigned long KEEL_PGO_counts[];
extern const unsigned long KEEL_PGO_meta[3];

static int KEEL_PGO_write_all(int fd, const void *buffer, unsigned long size)
{
    const unsigned char *bytes = buffer;
    while (size) {
        long written = write(fd, bytes, size);
        if (written < 0) {
            if (*PROFILE_ERRNO_FN() == eintr)
                continue;
            return -1;
        }
        if (written == 0)
            return -1;
        bytes += written;
        size -= (unsigned long)written;
    }
    return 0;
}

static void KEEL_PGO_dump(void)
{
    unsigned long path_len = KEEL_PGO_meta[0];
    unsigned long header_len = KEEL_PGO_meta[1];
    unsigned long counters = KEEL_PGO_meta[2];
    char path[max_path_len];
    for (unsigned long i = 0; i < path_len; ++i)
        path[i] = KEEL_PGO_path[i];

    int fd = mkstemp(path);
    if (fd < 0)
        return;

    int status = KEEL_PGO_write_all(fd, KEEL_PGO_header, header_len);
    for (unsigned long first = 0; first < counters && status == 0;) {
        unsigned long snapshot[256];
        unsigned long count = counters - first;
        if (count > sizeof snapshot / sizeof snapshot[0])
            count = sizeof snapshot / sizeof snapshot[0];
        for (unsigned long i = 0; i < count; ++i)
            snapshot[i] = __atomic_load_n(KEEL_PGO_counts + first + i, relaxed);
        status = KEEL_PGO_write_all(fd, snapshot, count * sizeof snapshot[0]);
        first += count;
    }
    if (close(fd) != 0 || status != 0)
        unlink(path);
}

__attribute__((constructor))
static void KEEL_PGO_register(void)
{
    atexit(KEEL_PGO_dump);
}
