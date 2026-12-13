enum { relaxed = 0, eintr = 4 };

extern int atexit(void (*callback)(void));
extern int *PROFILE_ERRNO_FN(void);
extern int mkstemp(char *path);
extern long write(int fd, const void *data, unsigned long size);
extern int close(int fd);
extern int unlink(const char *path);

extern const char KEEL_PGO_path[PROFILE_PATH_LEN];
extern const unsigned char KEEL_PGO_header[PROFILE_HEADER_LEN];
extern unsigned long KEEL_PGO_counts[PROFILE_COUNTERS];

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
    char path[PROFILE_PATH_LEN];
    for (unsigned long i = 0; i < sizeof path; ++i)
        path[i] = KEEL_PGO_path[i];

    int fd = mkstemp(path);
    if (fd < 0)
        return;

    int status = KEEL_PGO_write_all(fd, KEEL_PGO_header, sizeof KEEL_PGO_header);
    for (unsigned long first = 0; first < PROFILE_COUNTERS && status == 0;) {
        unsigned long snapshot[256];
        unsigned long count = PROFILE_COUNTERS - first;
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
