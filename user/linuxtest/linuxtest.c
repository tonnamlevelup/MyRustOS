/* linuxtest - a real Linux program (raw Linux system calls, no library) that checks src/linux.rs
   It is linked as a static PIE for Linux, so the same file also runs on a real Linux PC. */
#include "linux.h"

static int failed;
static void check(const char *name, int ok, long got) {
    say(ok ? "PASS  " : "FAIL  "); say(name);
    if (!ok) { say("  got "); number(got); failed++; }
    say("\n");
}

/* signals */
static volatile int caught, caught_twice;
static void on_signal(int n) { caught = n; caught_twice++; }
__attribute__((naked)) static void go_back(void) { __asm__("mov $15, %eax\n syscall"); }
static void handle(int n, void *what, long flags) {
    struct { void *handler; long flags; void *restorer; u64 mask; } a;
    a.handler = what; a.flags = flags | 0x04000000; a.restorer = (void *)here((char *)go_back); a.mask = 0;
    S4(13, n, &a, 0, 8);
}
static long status_of(long pid) { int st = -1; long r = S4(61, pid, &st, 0, 0); return r == pid ? st : -1000 - r; }

/* the stack grows by itself up to 8 MB: touch it far below what the program was given, give it back, again.
   Thousands of page faults a second, so a timer interrupt lands in the middle of handling one sooner or later. */
static int stack_rounds(long ticks) {
    volatile char here_now = 1;
    char *top = (char *)(((u64)&here_now - 1200000) & ~65535ul), *low = top - 5 * 1024 * 1024;
    long start[2], now[2];
    int ok = 1;
    volatile double keep = 6.5;
    S4(228, 1, start, 0, 0);
    do {
        for (int n = 0; n < 8; n++) {
            for (char *p = top; p > low; p -= 65536) *(volatile char *)p = (char)((u64)p >> 16);
            for (char *p = top; p > low; p -= 65536) ok &= *(volatile char *)p == (char)((u64)p >> 16) && p[-1] == 0;
            S4(11, low, top + 4096 - low, 0, 0);
        }
        S4(228, 1, now, 0, 0);
    } while ((now[0] - start[0]) * 100 + (now[1] - start[1]) / 10000000 < ticks);
    return ok && keep == 6.5 && here_now == 1;
}

/* threads */
long clone_raw(long flags, u64 *stack, u32 *parent_id, u32 *child_id, void *tls);
__asm__("clone_raw: mov %rcx, %r10\n mov $56, %eax\n syscall\n test %rax, %rax\n jnz 1f\n"
        " xor %ebp, %ebp\n pop %rdi\n pop %rax\n call *%rax\n xor %edi, %edi\n mov $60, %eax\n syscall\n1: ret\n");
typedef struct { volatile u32 id, again; u64 *stack; } Thread;
static int begin(Thread *t, void (*f)(void *), void *arg) {
    if (!t->stack) t->stack = (u64 *)S6(9, 0, 65536, 3, 0x22, -1, 0);
    u64 *top = t->stack + 8192 - 2;
    top[0] = (u64)arg; top[1] = (u64)f;
    t->id = 1;
    /* VM FS FILES SIGHAND THREAD SYSVSEM SETTLS PARENT_SETTID CHILD_CLEARTID */
    return clone_raw(0x3D0F00, top, (u32 *)&t->id, (u32 *)&t->id, t->stack);
}
static void join(Thread *t) { u32 v; while ((v = __atomic_load_n(&t->id, __ATOMIC_SEQ_CST))) S4(202, &t->id, 0, v, 0); }
static volatile u32 lock, go, seen, quit;
static volatile long counter, same_pid, woken;
static volatile u32 *shared_page;
static void take(void) {
    u32 v = 0;
    if (__atomic_compare_exchange_n(&lock, &v, 1, 0, __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST)) return;
    while (__atomic_exchange_n(&lock, 2, __ATOMIC_SEQ_CST)) S4(202, &lock, 128, 2, 0);
}
static void give(void) { if (__atomic_exchange_n(&lock, 0, __ATOMIC_SEQ_CST) == 2) S4(202, &lock, 129, 1, 0); }
static void adder(void *arg) {
    for (int i = 0; i < 50000; i++) { take(); counter++; give(); }
    if (S0(39) == (long)arg && S0(186) != (long)arg) __atomic_add_fetch(&same_pid, 1, __ATOMIC_SEQ_CST);
}
static void reader(void *arg) {
    u32 last = 0;
    while (!quit) if (go != last) { last = go; u32 v = *shared_page; __atomic_store_n(&seen, v, __ATOMIC_SEQ_CST); }
}
static void sleeper(void *arg) { woken = S4(202, &go, 0, go, 0); }
static void ender(void *arg) { S1(231, 5); }
static void nothing(void *arg) {}
static void mapper(void *arg) {
    for (int i = 0; i < 300; i++) {
        u64 *p = (u64 *)S6(9, 0, 32768, 3, 0x22, -1, 0);
        if ((long)p < 0 && (long)p > -4096) return;
        for (int k = 0; k < 4096; k += 512) if (p[k]) return; else p[k] = (u64)arg;
        for (int k = 0; k < 4096; k += 512) if (p[k] != (u64)arg) return;
        S2(11, p, 32768);
    }
    __atomic_add_fetch(&same_pid, 1, __ATOMIC_SEQ_CST);
}

/* wide registers: every thread keeps its own numbers in all 16 while the others do the same, through system calls,
   page faults and signals whose handler wipes them */
static int wide_ok, wide_hits;
static void wipe(int n) { __asm__ volatile("vzeroall" ::: "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8", "xmm9", "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", "xmm15"); __atomic_add_fetch(&wide_hits, 1, __ATOMIC_SEQ_CST); }
static void wide(void *arg) {
    u64 in[64], out[64];
    long pid = S0(39), me = S0(186);
    for (int round = 0; round < 1500; round++) {
        for (int i = 0; i < 64; i++) in[i] = ((u64)arg << 48) + ((u64)round << 16) + i;
        long number = round % 50 == 7 ? 234 : 39, a = pid, b = me, c = 12; /* tgkill or getpid */
        u64 *fresh = round % 100 == 3 ? (u64 *)S6(9, 0, 4096, 3, 0x22, -1, 0) : &in[0];
        u64 keep = *(fresh == in ? in : &in[1]);
        __asm__ volatile(
            "vmovdqu 0(%[in]), %%ymm0\n vmovdqu 32(%[in]), %%ymm1\n vmovdqu 64(%[in]), %%ymm2\n vmovdqu 96(%[in]), %%ymm3\n"
            "vmovdqu 128(%[in]), %%ymm4\n vmovdqu 160(%[in]), %%ymm5\n vmovdqu 192(%[in]), %%ymm6\n vmovdqu 224(%[in]), %%ymm7\n"
            "vmovdqu 256(%[in]), %%ymm8\n vmovdqu 288(%[in]), %%ymm9\n vmovdqu 320(%[in]), %%ymm10\n vmovdqu 352(%[in]), %%ymm11\n"
            "vmovdqu 384(%[in]), %%ymm12\n vmovdqu 416(%[in]), %%ymm13\n vmovdqu 448(%[in]), %%ymm14\n vmovdqu 480(%[in]), %%ymm15\n"
            "movq %[keep], (%[fresh])\n syscall\n movl $3000, %%ecx\n 5: pause\n decl %%ecx\n jnz 5b\n"
            "vmovdqu %%ymm0, 0(%[out])\n vmovdqu %%ymm1, 32(%[out])\n vmovdqu %%ymm2, 64(%[out])\n vmovdqu %%ymm3, 96(%[out])\n"
            "vmovdqu %%ymm4, 128(%[out])\n vmovdqu %%ymm5, 160(%[out])\n vmovdqu %%ymm6, 192(%[out])\n vmovdqu %%ymm7, 224(%[out])\n"
            "vmovdqu %%ymm8, 256(%[out])\n vmovdqu %%ymm9, 288(%[out])\n vmovdqu %%ymm10, 320(%[out])\n vmovdqu %%ymm11, 352(%[out])\n"
            "vmovdqu %%ymm12, 384(%[out])\n vmovdqu %%ymm13, 416(%[out])\n vmovdqu %%ymm14, 448(%[out])\n vmovdqu %%ymm15, 480(%[out])\n vzeroupper\n"
            : "+a"(number), "+D"(a), "+S"(b), "+d"(c)
            : [in] "r"(in), [out] "r"(out), [fresh] "r"(fresh), [keep] "r"(keep)
            : "rcx", "r11", "memory", "cc", "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8", "xmm9", "xmm10", "xmm11", "xmm12", "xmm13", "xmm14", "xmm15");
        for (int i = 0; i < 64; i++) if (in[i] != out[i]) return;
        if (fresh != in) S2(11, fresh, 4096);
    }
    __atomic_add_fetch(&wide_ok, 1, __ATOMIC_SEQ_CST);
}

/* unix sockets: programs on this machine talking to each other */
typedef struct { void *name; u32 name_length; struct { void *p; u64 n; } *parts; u64 count; void *control; u64 control_length; u32 flags; } Message;
typedef struct { u16 family; char path[108]; } Name;
static long send_fds(long s, const char *text, u64 n, int *fds, int count) {
    struct { u64 n; u32 level, type; int fds[8]; } c = {16 + 4 * count, 1, 1, {0}};
    for (int i = 0; i < count; i++) c.fds[i] = fds[i];
    struct { void *p; u64 n; } part = {(void *)text, n};
    Message m = {0, 0, (void *)&part, 1, count ? &c : 0, count ? 16 + 4 * count : 0, 0};
    return S3(46, s, &m, 0);
}
static struct { u64 n; u32 level, type; int fds[8]; } got_control;
static u32 got_flags;
static long receive_fds(long s, char *out, u64 n, int flags) {
    struct { void *p; u64 n; } part = {out, n};
    memset(&got_control, 0, sizeof got_control);
    Message m = {0, 0, (void *)&part, 1, &got_control, sizeof got_control, 0};
    long r = S3(47, s, &m, flags);
    got_flags = m.flags;
    return r;
}
static void unix_tests(void) {
    int two[2], back[2];
    char text[300];
    check("socketpair, both ways", S4(53, 1, 1, 0, two) == 0 && S3(1, two[0], "ping", 4) == 4 && S3(0, two[1], text, 99) == 4 && text[3] == 'g' && S3(1, two[1], "ok", 2) == 2 && S3(0, two[0], text, 99) == 2 && text[0] == 'o', 0);
    /* a child sends us an open file and the end of a pipe */
    long pid = S0(57);
    if (pid == 0) {
        int ends[2];
        S1(22, ends);
        long f = S3(2, "passed.txt", 0x242, 0600);
        S3(1, f, "from the child", 14); S3(8, f, 5, 0);
        int both[2] = {f, ends[0]};
        long r = send_fds(two[1], "x", 1, both, 2);
        S1(3, ends[0]); S3(1, ends[1], "pipe too", 8);
        S1(231, r == 1 ? 0 : 1);
    }
    long n = receive_fds(two[0], text, 9, 0x40000000);
    int f = got_control.fds[0], p = got_control.fds[1];
    check("a child passes two open files to us", n == 1 && status_of(pid) == 0 && got_control.n == 24 && got_control.type == 1 && S3(0, f, text, 99) == 9 && text[4] == 'c' && S3(72, f, 1, 0) == 1, got_control.n);
    check("the pipe that travelled still has its data", S3(0, p, text, 99) == 8 && text[5] == 't' && S3(0, p, text, 99) == 0, 0);
    S1(3, f); S1(3, p); S1(87, "passed.txt");
    u32 who[3], size = 12;
    check("SO_PEERCRED tells who is there", S6(55, two[0], 1, 17, who, &size, 0) == 0 && who[0] == S0(39) && who[1] == S0(102) && size == 12, who[0]);
    S1(3, two[1]);
    check("the other end closed: the end, then EPIPE", S3(0, two[0], text, 9) == 0 && S6(44, two[0], "x", 1, 0x4000, 0, 0) == -32, 0);
    S1(3, two[0]);
    /* a server with a name in the file system, and one with a name that is no file */
    for (int round = 0; round < 2; round++) {
        Name a = {1, "lt.sock"};
        if (round) { memset(a.path, 0, 108); memcpy(a.path + 1, "lt-abstract", 11); }
        long size_of = round ? 14 : 10, server = S3(41, 1, 1, 0);
        int fine = S3(49, server, &a, size_of) == 0 && S2(50, server, 5) == 0;
        if (!round) { struct { u64 dev, ino, nlink; u32 mode; u64 rest[20]; } st; fine = fine && S2(4, "lt.sock", &st) == 0 && (st.mode & 0170000) == 0140000 && S3(2, "lt.sock", 2, 0) == -6; }
        long other = S3(41, 1, 1, 0);
        fine = fine && S3(49, other, &a, size_of) == -98;
        S1(3, other);
        pid = S0(57);
        if (pid == 0) {
            long c = S3(41, 1, 1, 0);
            if (S3(42, c, &a, size_of) != 0) S1(231, 1);
            static char big[300000];
            for (int i = 0; i < 300000; i++) big[i] = (char)(i * 7);
            long at = 0;
            while (at < 300000) { long k = S3(1, c, big + at, 300000 - at); if (k <= 0) S1(231, 2); at += k; }
            S2(48, c, 1);
            S1(231, S3(0, c, big, 9) == 4 ? 0 : 3);
        }
        long c = S3(43, server, 0, 0), total = 0, good = 1, k;
        static char in[70000];
        while ((k = S3(0, c, in, 70000)) > 0) { for (long i = 0; i < k; i++) good &= in[i] == (char)((total + i) * 7); total += k; }
        S3(1, c, "done", 4);
        fine = fine && total == 300000 && good && status_of(pid) == 0;
        S1(3, c); S1(3, server);
        long late = S3(41, 1, 1, 0);
        fine = fine && S3(42, late, &a, size_of) == -111;
        S1(3, late);
        check(round ? "a server without a file name (abstract)" : "a server with a file name", fine, total);
    }
    S1(87, "lt.sock");
    /* messages keep their edges */
    S4(53, 1, 5, 0, two);
    S3(1, two[0], "one", 3); S3(1, two[0], "three", 5);
    long a1 = receive_fds(two[1], text, 2, 0), cut = got_flags & 0x20, a2 = S3(0, two[1], text, 99);
    check("SEQPACKET keeps the messages apart", a1 == 2 && cut && a2 == 5 && text[0] == 't', a2);
    S1(3, two[0]); S1(3, two[1]);
    Name d1 = {1, {0, 'd', '1'}}, d2 = {1, {0, 'd', '2'}}, from; u32 from_size = sizeof from;
    long s1 = S3(41, 1, 2, 0), s2 = S3(41, 1, 0x802, 0);
    S3(49, s1, &d1, 5); S3(49, s2, &d2, 5);
    check("DGRAM with names", S6(44, s1, "hi", 2, 0, &d2, 5) == 2 && S6(45, s2, text, 99, 0, &from, &from_size) == 2 && from_size == 5 && from.path[2] == '1' && S3(0, s2, text, 9) == -11, from_size);
    S1(3, s1); S1(3, s2);
    /* a socket sent into itself must not stay forever: 300 rounds with 200 KB each */
    for (int i = 0; i < 300; i++) {
        static char fill[100000];
        S4(53, 1, 0x801, 0, two); S4(53, 1, 0x801, 0, back);
        S3(1, two[0], fill, 100000); S3(1, back[0], fill, 100000);
        send_fds(two[0], "x", 1, back, 2); send_fds(back[0], "x", 1, two, 2);
        S1(3, two[0]); S1(3, two[1]); S1(3, back[0]); S1(3, back[1]);
    }
    check("sockets inside each other", S4(53, 1, 1, 0, two) == 0 && two[0] < 20, two[0]);
    S1(3, two[0]); S1(3, two[1]);
    /* memfd: seal it, hand it over, both see one memory */
    long m = S2(319, "shared", 2);
    S2(77, m, 8192);
    char *mine = (char *)S6(9, 0, 8192, 3, 1, m, 0);
    mine[5000] = 'M';
    int sealed = S3(72, m, 1033, 2 | 4) == 0 && S3(72, m, 1034, 0) == 6 && S2(77, m, 100) == -1 && S2(77, m, 10000) == -1 && S3(72, m, 1033, 8) == -16;
    S4(53, 1, 1, 0, two);
    pid = S0(57);
    if (pid == 0) {
        receive_fds(two[1], text, 9, 0);
        char *theirs = (char *)S6(9, 0, 8192, 3, 1, got_control.fds[0], 0);
        int ok = (long)theirs > 0 && theirs[5000] == 'M';
        theirs[0] = 'W';
        S1(231, ok ? 0 : 1);
    }
    int mm = m;
    send_fds(two[0], "m", 1, &mm, 1);
    check("a sealed memfd is one memory for two programs", sealed && status_of(pid) == 0 && mine[0] == 'W', sealed);
    S2(11, mine, 8192);
    check("no more writing after F_SEAL_WRITE", S3(72, m, 1033, 8) == 0 && S3(1, m, "x", 1) == -1 && S6(9, 0, 4096, 3, 1, m, 0) == -1, 0);
    S1(3, m); S1(3, two[0]); S1(3, two[1]);
}

/* the other kinds of descriptors, and system calls that programs of ordinary Linux distributions use */
/* the desktop is a Wayland compositor: say hello, ask for the list of what it offers, and wait until it has answered everything */
static void window_tests(void) {
    struct { unsigned short family; char path[108]; } a = {1, "/tmp/.run-"};
    static unsigned char in[4096];
    u32 uid = S0(102), hello[] = {1, 12 << 16 | 1, 2, 1, 12 << 16 | 0, 3}, bad[] = {77, 8 << 16};
    int at = 10, got = 0, names = 0, done = 0, shell = 0, digits = 1;
    for (u32 n = uid; n >= 10; n /= 10) digits++;
    for (int i = digits; i--; uid /= 10) a.path[at + i] = '0' + uid % 10;
    memcpy(a.path + at + digits, "/wayland-0", 11);
    int c = S3(41, 1, 1, 0);
    long joined = S3(42, c, &a, 110);
    S3(1, c, hello, 24);
    while (joined == 0 && !done && got < 4000) {
        long n = S3(0, c, in + got, 4096 - got);
        if (n <= 0) break;
        got += n;
        names = shell = done = 0;
        for (int p = 0; p + 8 <= got; ) {
            u32 *m = (u32 *)(in + p);
            if (m[0] == 2) names++;
            if (m[0] == 2 && same((char *)(m + 4), "xdg_wm_base")) shell = 1;
            if (m[0] == 3) done = 1;
            p += m[1] >> 16;
        }
    }
    check("the desktop offers windows to programs (Wayland)", joined == 0 && names >= 10 && shell && done, joined ? joined : names);
    S3(1, c, bad, 8);
    long n = 1;
    for (got = 0; n > 0; got += n > 0 ? n : 0) n = S3(0, c, in, 4096);
    check("a program that breaks the rules is told so and cut off", n == 0 && got > 16, got);
    S1(3, c);
}

/* The cage: what a browser asks for before it runs the code of a web page. The child plays the web page that broke out of the
   JavaScript engine and tries everything it can think of. It answers with the number of the first thing that went wrong. */
#define TRY(ok) do { step++; if (!(ok)) S1(231, step); } while (0)
static long text_into(const char *path, const char *text) {
    long f = S4(257, -100, path, 1, 0), r = f < 0 ? f : S3(1, f, text, len(text));
    if (f >= 0) S1(3, f);
    return r;
}
static void map_of(char *b, long inside, long outside) { /* "inside outside 1" */
    int at = 0;
    for (int k = 0; k < 2; k++) {
        long v = k ? outside : inside; char d[12]; int n = 0;
        do d[n++] = '0' + v % 10, v /= 10; while (v);
        while (n) b[at++] = d[--n];
        b[at++] = ' ';
    }
    b[at++] = '1'; b[at++] = '\n'; b[at] = 0;
}
static void prisoner(long outside, int door, int pipe_end) {
    int step = 0, st, pair[2];
    char mine[40], fake[40], group[40];
    long uid = S0(102), gid = S0(104);
    struct { unsigned short family; char path[20]; } secret = {1, "\0linuxtest-secret"};
    map_of(mine, uid, uid); map_of(fake, 0, uid); map_of(group, gid, gid);
    TRY(S0(39) == 1 && S0(186) == 1);                                       /* number 1 in a world of its own */
    TRY(S0(110) == 0);                                                      /* the parent is out of sight */
    TRY(S2(62, outside, 9) == -3 && S3(234, outside, outside, 9) == -3);    /* nobody out there to kill */
    TRY(S2(62, -outside, 9) == -3);
    TRY(S2(434, outside, 0) == -3);
    TRY(text_into("/proc/self/uid_map", fake) == -1);                       /* cannot call itself root */
    TRY(text_into("/proc/self/uid_map", mine) == len(mine));
    TRY(text_into("/proc/self/uid_map", mine) == -1);                       /* only once */
    TRY(text_into("/proc/self/gid_map", group) == -1 && text_into("/proc/self/setgroups", "deny") == 4 && text_into("/proc/self/gid_map", group) == len(group));
    TRY(S0(102) == uid && S1(105, 0) == -1);                                /* still the same user, not root */
    TRY(S3(41, 2, 1, 0) < 0 && S3(41, 10, 2, 0) < 0);                       /* no network */
    long u = S3(41, 1, 1, 0);
    TRY(S3(42, u, &secret, 19) == -111);                                    /* names without a file stop at the wall as well */
    TRY(S1(161, "/tmp") == -1);                                             /* only into the empty room */
    TRY(S1(161, "/proc/self/fdinfo/") == 0 && S1(80, "/") == 0);
    TRY(S4(257, -100, "/etc/passwd", 0, 0) == -2 && S4(257, -100, "/proc/self/status", 0, 0) == -2 && S4(257, -100, "/dev/null", 0, 0) == -2);
    TRY(S4(257, -100, "../../../etc/passwd", 0, 0) == -2 && S4(257, -100, "/tmp", 0x10000, 0) == -2 && S4(257, -100, "/home/../etc/passwd", 0, 0) == -2);
    TRY(S4(257, -100, "/x", 0x41, 0666) < 0 && S2(83, "/x", 0777) < 0 && S2(82, "/etc/passwd", "/y") < 0);
    TRY(S4(257, door, "../etc/passwd", 0, 0) == -2 && S4(257, door, "self/../../etc/passwd", 0, 0) == -2); /* nor up from a folder opened before */
    TRY(S3(59, "/bin/sh", 0, 0) < 0);
    long kid = S2(56, 17, 0);
    if (!kid) S1(231, S0(39) == 2 && S0(110) == 1 ? 0 : 1);
    TRY(kid == 2 && S4(61, -1, &st, 0, 0) == 2 && st == 0);                 /* its children count on from there */
    kid = S2(56, 0x20000000 | 17, 0);                                       /* a cage in the cage */
    if (!kid) S1(231, S0(39) == 1 && S2(62, 2, 0) == -3 ? 0 : 1);
    TRY(kid == 3 && status_of(kid) == 0);
    struct { u32 version; int pid; } head = {0x20080522, 0};
    u32 none[6] = {0}, all[6] = {~0u, ~0u, 0, 0x1FF, 0x1FF, 0};
    TRY(S2(126, &head, none) == 0 && S2(126, &head, all) == -1);            /* rights given away do not come back */
    TRY(S1(161, "/") == -1 && S2(56, 0x20000000 | 17, 0) == -1);
    TRY(S4(53, 1, 1, 0, pair) == 0);                                        /* what it may keep still works */
    if (!S0(57)) for (;;) S0(34);                                           /* left behind: must end together with number 1 */
    S3(1, pipe_end, "x", 1);
    S1(231, 0);
}

static volatile long trap_data, trap_call, trap_code;
static void on_trap(int n, u8 *info, u8 *context) {
    trap_data = *(int *)(info + 4); trap_code = *(int *)(info + 8); trap_call = *(int *)(info + 24);
    if (*(long *)(context + 40 + 13 * 8) == trap_call) *(long *)(context + 40 + 13 * 8) = 1234; /* the answer of the call */
}
typedef struct { u16 code; u8 yes, no; u32 k; } Step;
static long filter(Step *s, int n) { struct { u16 n; Step *s; } p = {n, s}; return S3(317, 1, 0, &p); }
static void filtered(void *unused) { S1(231, S0(110) == -7 ? 0 : 1); }
static void watched(int kind) {
    int step = 0;
    Step good[] = {{0x20, 0, 0, 4}, {0x15, 1, 0, 0xC000003E}, {6, 0, 0, 0x80000000}, {0x20, 0, 0, 0}, {0x15, 0, 1, 110}, {6, 0, 0, 0x50007},
        {0x15, 0, 1, 999}, {6, 0, 0, 0x30037}, {0x15, 0, 1, 63}, {6, 0, 0, 0x80000000}, {0x15, 0, 3, 157}, {0x20, 0, 0, 16}, {0x15, 0, 1, 77}, {6, 0, 0, 0x50009}, {6, 0, 0, 0x7FFF0000}};
    Step far[] = {{0x15, 200, 0, 1}, {6, 0, 0, 0x7FFF0000}}, open_end[] = {{0, 0, 0, 1}}, outside[] = {{0x20, 0, 0, 64}, {6, 0, 0, 0}}, loose[] = {{6, 0, 0, 0x7FFF0000}};
    TRY(S3(317, 1, 0, 0) == -14);
    TRY(filter(good, 15) == -13);                                           /* first the promise never to gain rights */
    TRY(S6(157, 39, 0, 0, 0, 0, 0) == 0 && S6(157, 38, 1, 0, 0, 0, 0) == 0 && S6(157, 39, 0, 0, 0, 0, 0) == 1);
    TRY(filter(far, 2) == -22 && filter(open_end, 1) == -22 && filter(outside, 2) == -22 && filter(good, 0) == -22);
    TRY(S0(110) > 0 && filter(good, 15) == 0);
    TRY(S0(110) == -7 && S0(39) > 0);                                       /* one call gets an error, the rest go on */
    TRY(S6(157, 77, 0, 0, 0, 0, 0) == -9 && S6(157, 21, 0, 0, 0, 0, 0) == 2); /* it sees the arguments */
    TRY(filter(loose, 1) == 0 && S0(110) == -7);                            /* a second filter cannot loosen the first */
    handle(31, on_trap, 4);
    TRY(S0(999) == 1234 && trap_data == 0x37 && trap_call == 999 && trap_code == 1); /* the program answers by itself */
    long kid = S0(57);
    if (!kid) S1(231, S0(110) == -7 ? 0 : 1);
    TRY(status_of(kid) == 0);                                               /* children have it too */
    if (kind == 1) { static Thread t; begin(&t, filtered, 0); for (;;) S0(34); } /* and threads */
    handle(31, 0, 0);
    if (kind == 2) S0(999);                                                 /* nobody answers: the end */
    if (kind == 3) { static char name[400]; S1(63, name); }
    S1(231, 0);
}
static void cage_tests(void) {
    int ends[2]; char c;
    struct { unsigned short family; char path[20]; } secret = {1, "\0linuxtest-secret"};
    long server = S3(41, 1, 1, 0), door = S4(257, -100, "/proc", 0x10000, 0), me = S0(39), st;
    S3(49, server, &secret, 19); S2(50, server, 5);
    S2(293, ends, 0);
    check("walls we do not have are refused (mount, ipc, names)", S1(272, 0x20000) == -1 && S1(272, 0x8000000) == -1 && S2(56, 0x4000000 | 17, 0) == -1, S1(272, 0x20000));
    check("an ordinary user cannot leave the ground without a cage", S1(161, "/proc/self/fdinfo") == -1 && S2(56, 0x20000000 | 17, 0) == -1 && S2(56, 0x40000000 | 17, 0) == -1, S1(161, "/tmp"));
    long pid = S2(56, 0x70000000 | 17, 0);
    if (!pid) prisoner(me, door, ends[1]);
    S1(3, ends[1]);
    st = status_of(pid);
    check("a program in the cage cannot get out", pid > 1 && st == 0, st >> 8);
    int first = S3(0, ends[0], &c, 1), rest = S3(0, ends[0], &c, 1); /* the end of the pipe: the one it left behind is gone */
    check("everybody in the cage ends with number 1", first == 1 && rest == 0, rest);
    pid = S0(57);
    if (!pid) watched(0);
    st = status_of(pid);
    check("seccomp: a filter decides which system calls work", st == 0, st);
    pid = S0(57);
    if (!pid) watched(1);
    st = status_of(pid);
    check("seccomp: threads carry the filter", st == 0, st);
    pid = S0(57);
    if (!pid) watched(2);
    st = status_of(pid);
    check("seccomp: SIGSYS ends a program that does not expect it", (st & 127) == 31, st);
    pid = S0(57);
    if (!pid) watched(3);
    st = status_of(pid);
    check("seccomp: a forbidden call ends the program", (st & 127) == 31, st);
    S1(3, server); S1(3, door); S1(3, ends[0]);
}

static void fd_tests(void) {
    char text[400];
    u64 n = 0, t1[2], t2[2];
    u32 event[3];
    long ep = S1(291, 0), timer = S2(283, 1, 0x800);
    u64 when[4] = {0, 30000000, 0, 45000000};
    event[0] = 1; event[1] = 77; event[2] = 0;
    S4(233, ep, 1, timer, event);
    S2(228, 1, t1);
    check("timerfd is quiet until its time", S3(0, timer, &n, 8) == -11 && S4(286, timer, 0, when, 0) == 0 && S4(232, ep, event, 1, 0) == 0, 0);
    long r = S4(232, ep, event, 1, 1000);
    S2(228, 1, t2);
    long ms = (long)(t2[0] - t1[0]) * 1000 + ((long)t2[1] - (long)t1[1]) / 1000000;
    check("timerfd wakes epoll", r == 1 && event[1] == 77 && ms >= 44 && ms < 100 && S3(0, timer, &n, 8) == 8 && n >= 1, ms);
    u64 nap[2] = {0, 100000000};
    S2(35, nap, 0);
    check("timerfd counts the rings nobody read", S3(0, timer, &n, 8) == 8 && n >= 2 && n <= 5, n);
    S1(3, timer);
    /* edge triggered epoll: told once, told again when there is more */
    int ends[2];
    S2(293, ends, 0x800);
    event[0] = 1 | 1u << 31; S4(233, ep, 1, ends[0], event);
    event[0] = 4 | 1u << 31; S4(233, ep, 1, ends[1], event);
    long first = S4(232, ep, event, 1, 0), again = S4(232, ep, event, 1, 0);
    S3(1, ends[1], "a", 1);
    long came = S4(232, ep, event, 1, 100), quiet = S4(232, ep, event, 1, 0);
    S3(1, ends[1], "b", 1);
    long more = S4(232, ep, event, 1, 100);
    check("epoll edge: once for each thing that happens", first == 1 && again == 0 && came == 1 && quiet == 0 && more == 1, first * 10000 + again * 1000 + came * 100 + quiet * 10 + more);
    while (S3(1, ends[1], text, 400) > 0) ;
    long full = S4(232, ep, event, 1, 0) >= 0 && S4(232, ep, event, 1, 0) == 0;
    static char drain[70000];
    S3(0, ends[0], drain, 70000);
    check("epoll edge: there is room again", full && S4(232, ep, event, 1, 0) == 1 && event[0] == 4, event[0]);
    S1(3, ends[0]); S1(3, ends[1]); S1(3, ep);
    /* signals as a file */
    u64 set = 1 << 9 | 1 << 16, old;
    S4(14, 0, &set, &old, 8);
    long sfd = S4(289, -1, &set, 8, 0x800);
    int none = S3(0, sfd, text, 400) == -11;
    S2(62, S0(39), 10);
    check("signalfd reads a signal", none && S3(0, sfd, text, 400) == 128 && text[0] == 10 && *(u32 *)(text + 12) == S0(39), text[0]);
    long pid = S0(57);
    if (pid == 0) S1(231, 9);
    u32 info[32]; u64 second[2] = {1, 0};
    long got = S4(128, &set, info, second, 8);
    check("sigtimedwait gets SIGCHLD with its sender", got == 17 && info[4] == pid && info[6] == 9 && info[2] == 1, got);
    check("waitid", S6(247, 1, pid, info, 4 | 0x1000000, 0, 0) == 0 && info[4] == pid && status_of(pid) == 9 << 8 && S4(128, &set, 0, nap, 8) == -11, info[4]);
    S1(3, sfd); S4(14, 2, &old, 0, 8);
    pid = S0(57);
    if (pid == 0) { S2(35, nap, 0); S1(231, 0); }
    long pfd = S2(434, pid, 0);
    struct { int fd; u16 want, got; } ask = {pfd, 1, 0};
    int early = S3(7, &ask, 1, 0) == 0;
    check("pidfd tells when a program ends", pfd > 0 && early && S3(7, &ask, 1, 2000) == 1 && S4(424, pfd, 0, 0, 0) == -3 && status_of(pid) == 0, early);
    S1(3, pfd);
    /* vfork: the child uses our memory until it ends */
    static volatile int shared, spins; /* the child has another stack: nothing on ours can be reached the usual way */
    shared = 1;
    pid = sys(56, 0x100 | 0x4000 | 17, (long)(text + 384) & -16, 0, 0, 0, 0);
    if (pid == 0) { for (spins = 0; spins < 100000; spins++) __asm__ volatile("pause"); shared = 2; S1(231, 0); }
    check("vfork shares memory and waits", pid > 0 && shared == 2 && status_of(pid) == 0, shared);
    u32 child_id = 0;
    pid = sys(56, 0x1000000 | 17, 0, 0, (long)&child_id, 0, 0);
    if (pid == 0) S1(231, child_id == S0(39) ? 0 : 1);
    check("clone writes the child's number in the child", status_of(pid) == 0 && child_id == 0, child_id);
    /* named pipes */
    check("mkfifo", S3(133, "lt.fifo", 0010600, 0) == 0 && S3(133, "lt.fifo", 0010600, 0) == -17 && S3(2, "lt.fifo", 0x801, 0) == -6, 0);
    pid = S0(57);
    if (pid == 0) { long w = S3(2, "lt.fifo", 1, 0); S3(1, w, "through a name", 14); S1(231, 0); }
    long in = S3(2, "lt.fifo", 0, 0);
    check("two programs meet at a named pipe", in > 0 && S3(0, in, text, 99) == 14 && text[10] == 'n' && S3(0, in, text, 99) == 0 && status_of(pid) == 0, in);
    S1(3, in); S1(87, "lt.fifo");
    /* files */
    long a = S3(2, "lt.a", 0x242, 0600), b = S3(2, "lt.b", 0x242, 0600);
    for (int i = 0; i < 1000; i++) S3(1, a, "0123456789", 10);
    u64 at = 5;
    check("sendfile", S4(40, b, a, &at, 9000) == 9000 && at == 9005 && S3(8, b, 0, 1) == 9000 && S4(17, b, text, 5, 0) == 5 && text[0] == '5', at);
    S3(8, a, 0, 0);
    check("copy_file_range", S6(326, a, 0, b, 0, 100000, 0) == 10000 && S3(8, b, 0, 1) == 19000 && S6(326, a, 0, b, 0, 9, 0) == 0, 0);
    check("fallocate grows and punches holes", S4(285, b, 0, 0, 50000) == 0 && S3(8, b, 0, 2) == 50000 && S4(285, b, 3, 9000, 10) == 0 && S4(17, b, text, 12, 8999) == 12 && text[0] && !text[1] && !text[10] && text[11], 0);
    S1(87, "lt.a"); S1(87, "lt.b");
    long high = S3(72, a, 0, 600);
    check("close_range", high == 600 && S3(436, 500, 700, 4) == 0 && S3(72, high, 1, 0) == 1 && S3(436, 500, 700, 0) == 0 && S3(72, high, 1, 0) == -9, high);
    long copy = S1(32, a);
    S3(72, a, 4, 0x800);
    check("dup shares the flags", (S3(72, copy, 3, 0) & 0x800) != 0, S3(72, copy, 3, 0));
    S1(3, a); S1(3, b); S1(3, copy);
    /* limits, names, times */
    u64 limit[2] = {0, 0}, lower[2] = {40, 4096};
    S2(97, 7, limit);
    int set_ok = S2(160, 7, lower) == 0;
    long many = 0, last = 0;
    while ((last = S1(32, 0)) >= 0) many++;
    S3(436, 3, 100, 0);
    S2(160, 7, limit);
    check("RLIMIT_NOFILE is kept", set_ok && last == -24 && many < 40 && many > 20, many);
    char name[16] = {0};
    check("prctl names a thread, and never claims a wall that is not there", S2(157, 15, "renamed") == 0 && S2(157, 16, name) == 0 && same(name, "renamed") && S3(157, 22, 2, 0) == -14 && S3(157, 22, 1, 0) == -22 && S1(272, 0x20000) == -1, 0);
    S2(228, 1, t1);
    int steps = 0;
    for (int i = 0; i < 2000; i++) { S2(228, 1, t2); if (t2[0] < t1[0] || (t2[0] == t1[0] && t2[1] < t1[1])) { steps = -1; break; } if (t2[1] != t1[1]) steps++; memcpy(t1, t2, 16); }
    check("the clock is finer than a microsecond and never goes back", steps > 1500, steps);
    /* /proc and the terminal that is no window */
    long self = S3(2, "/proc/self/stat", 0, 0), got_stat = S3(0, self, text, 399);
    S1(3, self);
    long link = S3(89, "/proc/self", text + 300, 20), up = 0;
    for (int i = 0; i < link; i++) up = up * 10 + text[300 + i] - '0';
    check("/proc/self is us", got_stat > 60 && link > 0 && up == S0(39) && text[0] == text[300], up);
    long file = S3(2, "lt.p", 0x242, 0600);
    S3(1, file, "seen through /proc", 18);
    char name2[40] = "/proc/self/fd/";
    name2[14] = '0' + file; name2[15] = 0;
    long again2 = S3(2, name2, 0, 0), n2 = S3(89, name2, text, 200);
    check("/proc/self/fd opens the same file again", file < 10 && again2 > 0 && n2 > 5 && same((text[n2] = 0, text + n2 - 5), "/lt.p") && S3(0, again2, text, 99) == 18 && text[5] == 't', again2);
    S1(3, file); S1(3, again2); S1(87, "lt.p");
    long master = S3(2, "/dev/ptmx", 0x902, 0);
    u32 number2 = 99, zero2 = 0;
    char pts[20] = "/dev/pts/";
    int opened = S3(2, "/dev/pts/77", 2, 0) == -2 && S3(16, master, 0x80045430, &number2) == 0 && number2 < 10;
    pts[9] = '0' + number2; pts[10] = 0;
    opened = opened && S3(2, pts, 0x902, 0) == -5 && S3(16, master, 0x40045431, &zero2) == 0; /* locked until the owner opens it */
    long slave = S3(2, pts, 0x902, 0);
    check("a pseudo-terminal", master > 0 && opened && slave > 0, slave);
    S3(1, master, "ab\177c\r", 5);
    S1(35, nap);
    long line = S3(0, slave, text, 99);
    check("typing on it: Backspace works and Enter ends the line", line == 3 && text[0] == 'a' && text[1] == 'c' && text[2] == '\n', line);
    S3(0, master, text, 399);
    S3(1, slave, "x\n", 2);
    check("printing on it: a line feed goes to the left edge", S3(0, master, text, 99) == 3 && text[1] == '\r', text[1]);
    pid = S0(57);
    if (pid == 0) { S0(112); S1(3, slave); slave = S3(2, pts, 2, 0); S3(0, slave, text, 9); S1(231, 1); }
    S1(35, nap);
    S3(1, master, "\003", 1);
    check("Ctrl+C there stops the program that uses it", status_of(pid) == 2, 0);
    S1(3, slave); S3(0, master, text, 399);
    check("nobody uses it any more", S3(0, master, text, 9) == -5, 0);
    S1(3, master);
    if (S0(102) != 0) {
        u32 mine2 = S0(102), who2[3];
        check("a user cannot become root", S1(105, 0) == -1 && S3(117, 0, 0, 0) == -1 && S1(161, "/") == -1 && S2(116, 0, 0) == -1 && S3(117, -1, mine2, mine2) == 0 && S3(118, &who2[0], &who2[1], &who2[2]) == 0 && who2[1] == mine2, 0);
    } else {
        pid = S0(57);
        if (pid == 0) {
            /* root puts itself in a folder and becomes somebody else: no way back */
            S2(83, "ltroot", 0755); S2(83, "ltroot/in", 0755); S2(88, "/in", "ltroot/away");
            int ok = S1(161, "ltroot") == 0 && S1(80, "/") == 0 && S2(4, "/in", text) == 0 && S2(4, "/../../in", text) == 0 && S2(4, "/away", text) == 0 && S2(4, "/etc/passwd", text) == -2;
            ok = ok && S2(116, 0, 0) == 0 && S3(119, 1234, 1234, 1234) == 0 && S3(117, 1234, 1234, 1234) == 0 && S0(107) == 1234 && S1(105, 0) == -1 && S2(83, "/no", 0755) == -13;
            S1(231, ok ? 0 : 1);
        }
        check("chroot and setresuid", status_of(pid) == 0, 0);
        S1(84, "ltroot/in"); S1(87, "ltroot/away"); S1(84, "ltroot");
    }
    u64 used[18];
    for (volatile int i = 0; i < 30000000; i++) ;
    check("getrusage", S2(98, 0, used) == 0 && used[0] * 1000000 + used[1] > 5000, used[1]);
}

static u32 op_first, op_second;
static volatile int op_woken;
static void second_waiter(void *unused) {
    (void)unused;
    u64 limit[2] = {3, 0};
    op_woken = S4(202, &op_second, 128, 0, limit) == 0 ? 1 : 2;
}

static void thread_tests(void) {
    static Thread t[8];
    u64 nap[2] = {0, 50000000};
    long pid = S0(39);
    for (int i = 0; i < 8; i++) begin(&t[i], adder, (void *)pid);
    for (int i = 0; i < 8; i++) join(&t[i]);
    check("8 threads with a futex lock", counter == 400000, counter);
    check("threads share the pid but not the thread id", same_pid == 8, same_pid);
    same_pid = 0;
    for (int i = 0; i < 8; i++) begin(&t[i], mapper, (void *)(long)(i + 1));
    for (int i = 0; i < 8; i++) join(&t[i]);
    check("8 threads use mmap and munmap at once", same_pid == 8, same_pid);
    u32 ax = 1, bx, cx, dx;
    __asm__ volatile("cpuid" : "+a"(ax), "=b"(bx), "=c"(cx), "=d"(dx));
    if (cx >> 27 & cx >> 28 & 1) {
        handle(12, (void *)here((char *)wipe), 0);
        for (int i = 0; i < 8; i++) begin(&t[i], wide, (void *)(long)(i + 1));
        for (int i = 0; i < 8; i++) join(&t[i]);
        check("AVX registers belong to one thread, also in signals and page faults", wide_ok == 8 && wide_hits == 240, wide_ok * 1000 + wide_hits);
    } else say("skip  AVX: this computer does not have it\n");
    shared_page = (u32 *)S6(9, 0, 4096, 3, 0x22, -1, 0);
    begin(&t[0], reader, 0);
    u32 round = 1;
    u64 t1[2], t2[2];
    S2(228, 1, t1);
    for (; round <= 500; round++) {
        S6(9, shared_page, 4096, 3, 0x32, -1, 0); /* new memory at the same address */
        *shared_page = round;
        __atomic_store_n(&go, round, __ATOMIC_SEQ_CST);
        while (__atomic_load_n(&seen, __ATOMIC_SEQ_CST) != round) { S2(228, 1, t2); if (t2[0] > t1[0] + 20) goto stale; }
    }
stale:
    quit = 1;
    join(&t[0]);
    check("other cores forget unmapped memory", round == 501, round);
    begin(&t[0], sleeper, 0);
    S2(35, nap, 0);
    S3(234, pid, t[0].id, 10);
    join(&t[0]);
    check("a signal wakes one thread from a futex", woken == -4 && caught == 10, woken);
    begin(&t[0], second_waiter, 0);
    S2(35, nap, 0);
    long both_woken = S6(202, &op_first, 5 | 128, 1, 1, &op_second, 1 << 28 | 7 << 12); /* second += 7; if it was 0 wake its waiter too */
    join(&t[0]);
    long none = S6(202, &op_first, 5 | 128, 1, 1, &op_second, 3 << 28 | 4 << 24 | 0xFFE << 12 | 9); /* second &= ~-2; it was not above 9 */
    check("one futex call changes a value and wakes its waiter", both_woken == 1 && op_woken == 1 && none == 0 && op_second == 1, both_woken * 100 + op_second);
    int made = 0;
    for (int i = 0; i < 500; i++) { if (begin(&t[1], nothing, 0) > 0) made++; join(&t[1]); }
    check("500 threads one after another", made == 500, made);
    long child = S0(57);
    if (child == 0) { begin(&t[2], ender, 0); for (;;) S0(34); }
    check("exit_group from a thread ends the program", status_of(child) == 5 << 8, 0);
    child = S0(57);
    if (child == 0) { quit = 0; begin(&t[3], sleeper, 0); u64 half[2] = {0, 50000000}; S2(35, half, 0); S1(231, 6); }
    check("exit with a thread still sleeping", status_of(child) == 6 << 8, 0);
}

/* sockets */
static u8 *address(int port) {
    static u8 a[2][16]; static int turn;
    u8 *p = a[turn ^= 1];
    memset(p, 0, 16);
    p[0] = 2; p[2] = port >> 8; p[3] = port; p[4] = 127; p[7] = 1;
    return p;
}
static int port_of(int fd) { u8 a[16]; u32 n = 16; S3(51, fd, a, &n); return a[2] << 8 | a[3]; }

/* memory as on Linux: rights for every page, copy-on-write, shared mappings, dates of RAM on demand */
static volatile u64 bad_at; static u8 *trap_page;
static void on_fault(int n, void *info, void *context) {
    bad_at = *(u64 *)((u8 *)info + 16); caught = n;
    S3(10, trap_page, 4096, 3); /* allow it: the same instruction works the second time */
}
static long resident(void) { char b[200]; long f = S3(2, "/proc/self/statm", 0, 0), n = S3(0, f, b, 199), i = 0, v = 0; S1(3, f); b[n > 0 ? n : 0] = 0; while (b[i] && b[i] != ' ') i++; for (i++; b[i] >= '0' && b[i] <= '9'; i++) v = v * 10 + b[i] - '0'; return v; }
static void memory_tests(void) {
    static u8 buffer[8192];
    long before = resident();
    u8 *big = (u8 *)S6(9, 0, 256 << 20, 3, 0x22, -1, 0);
    long reserved = resident() - before;
    for (long i = 0; i < 4 << 20; i += 4096) big[i] = 1;
    long used = resident() - before;
    check("memory costs RAM only when it is touched", (long)big > 0 && reserved < 20 && used >= 1024 && used < 1100, used);
    u8 in[3] = {9, 9, 9};
    /* two pages just written, and one far behind them (the kernel may hand out the next few ahead of time) */
    long core = S3(27, big + (4 << 20) - 8192, 8192, in) | S3(27, big + (64 << 20), 4096, in + 2);
    check("mincore tells which pages are in memory", core == 0 && in[0] == 1 && in[1] == 1 && in[2] == 0 && S3(27, big + 1, 4096, in) == -22, in[0] * 100 + in[1] * 10 + in[2]);
    /* asking about memory nobody asked for: "nothing there" (-12), also for page 0. Claude Code will not start otherwise */
    int nothing = S3(28, 0, 4096, 0) == -12 && S3(26, 0, 4096, 1) == -12 && S3(27, 0, 4096, in) == -12;
    S3(11, big + (128 << 20), 4096, 0);
    int hole = S3(28, big + (127 << 20), 2 << 20, 0) == -12 && S3(26, big + (127 << 20), 2 << 20, 1) == -12 && S3(28, big, 4096, 0) == 0 && S3(26, big, 4096, 1) == 0;
    check("madvise, msync and mincore say when nothing is there", nothing && hole, nothing * 10 + hole);
    check("madvise refuses what it does not do", S3(28, big, 4096, 18) == -22 && S3(28, big, 4096, -1) == -22 && S3(28, big + 1, 4096, 0) == -22 && S3(26, big, 4096, 5) == -22, 0);
    check("madvise gives it back, zeroed", S3(28, big, 4 << 20, 4) == 0 && resident() - before < 40 && big[0] == 0 && big[8192] == 0, resident() - before);
    big[5] = 77;
    long child = S0(57);
    if (!child) { big[5] = 1; big[4096] = 2; S1(60, big[5] == 1 ? 9 : 1); }
    check("fork: the child writes its own copy", status_of(child) == 9 << 8 && big[5] == 77 && big[4096] == 0, big[5]);
    before = resident();
    child = S0(57);
    if (!child) S1(60, resident() > 0 ? 3 : 4);
    check("fork copies nothing until somebody writes", status_of(child) == 3 << 8 && resident() - before < 20, resident() - before);
    u8 *both = (u8 *)S6(9, 0, 8192, 3, 0x21, -1, 0);
    child = S0(57);
    if (!child) { both[4096] = 42; *(volatile u32 *)both = 1; S4(202, both, 1, 1, 0); S1(60, 0); }
    while (*(volatile u32 *)both == 0) S4(202, both, 0, 0, 0);
    check("shared memory and a futex between two programs", status_of(child) == 0 && both[4096] == 42, both[4096]);
    struct { void (*f)(int, void *, void *); long flags; void (*back)(void); u64 mask; } act;
    act.f = (void *)here((char *)on_fault), act.flags = 0x4000004, act.back = (void *)here((char *)go_back), act.mask = 0;
    S4(13, 11, &act, 0, 8);
    trap_page = big + (8 << 20); trap_page[0] = 5;
    caught = 0;
    check("mprotect: no writing", S3(10, trap_page, 4096, 1) == 0 && trap_page[0] == 5 && caught == 0, caught);
    *(volatile u8 *)(trap_page + 9) = 6;
    check("a write there gives SIGSEGV with the address", caught == 11 && bad_at == (u64)trap_page + 9 && trap_page[9] == 6 && trap_page[0] == 5, caught);
    caught = 0; S3(10, trap_page, 4096, 0);
    long seen = *(volatile u8 *)trap_page;
    check("PROT_NONE keeps the contents", caught == 11 && seen == 5, seen);
    act.f = 0; act.flags = 0x4000000; S4(13, 11, &act, 0, 8);
    child = S0(57);
    if (!child) { big[100] = 0xC3; ((void (*)(void))(big + 100))(); S1(60, 0); }
    check("data cannot be run as code", status_of(child) == 11, 0);
    child = S0(57);
    if (!child) { *(volatile u8 *)check = 1; S1(60, 0); }
    check("the code of a program cannot be written", status_of(child) == 11, 0);
    u8 *m = (u8 *)S6(9, 0, 1 << 20, 3, 0x22, -1, 0);
    m[0] = 1, m[(1 << 20) - 1] = 2;
    u8 *n = (u8 *)S6(25, m, 1 << 20, 300 << 20, 1, 0, 0);
    check("mremap moves without copying", (long)n > 0 && n[0] == 1 && n[(1 << 20) - 1] == 2 && n[200 << 20] == 0, (long)n);
    S2(11, n, 300 << 20), S2(11, big, 256 << 20);
    /* a file seen through memory, through read() and by another program: always the same bytes */
    long fd = S3(2, "ltmap", 0x242, 0644);
    S2(77, fd, 200000);
    u8 *f = (u8 *)S6(9, 0, 200000, 3, 1, fd, 0), *g = (u8 *)S6(9, 0, 200000, 1, 1, fd, 0), *own = (u8 *)S6(9, 0, 200000, 3, 2, fd, 0);
    f[70000] = 'A'; own[70001] = 'P';
    check("a write to a mapped file is seen by read()", (long)f > 0 && S4(17, fd, buffer, 3, 70000) == 3 && buffer[0] == 'A' && buffer[1] == 0, (long)f);
    S4(18, fd, "BC", 2, 70002);
    check("and write() is seen in the mapping", g[70002] == 'B' && f[70003] == 'C' && g[70000] == 'A', g[70002]);
    check("MAP_PRIVATE keeps its changes", own[70001] == 'P' && f[70001] == 0, 0);
    child = S0(57);
    if (!child) { f[5] = 'z'; S1(60, 0); }
    status_of(child);
    check("a child writes the same file", f[5] == 'z' && S3(26, f, 200000, 4) == 0, f[5]);
    S2(11, f, 200000), S2(11, g, 200000), S2(11, own, 200000), S1(3, fd), S1(87, "ltmap");
    fd = S2(319, "x", 0);
    check("memfd_create", fd > 0 && S2(77, fd, 4096) == 0 && S6(9, 0, 4096, 3, 1, fd, 0) > 0, fd);
    S1(3, fd);
    check("a mapping past the end of memory is refused", S6(9, 0, 1L << 45, 3, 0x22, -1, 0) == -12, 0);
    fd = S3(2, "/proc/self/maps", 0, 0);
    check("/proc/self/maps", S3(0, fd, buffer, 8191) > 200, 0);
    S1(3, fd);
}

/* locks on parts of a file: between programs (fcntl) and between openings (flock) */
typedef struct { short kind, from; int pad; long start, length; int pid, pad2; } Range;
static long lock_range(long fd, int command, int kind, long start, long length, Range *out) {
    Range r = {0};
    r.kind = kind, r.start = start, r.length = length;
    long e = S3(72, fd, command, &r);
    if (out) *out = r;
    return e;
}
static void lock_tests(void) {
    Range r;
    long fd = S3(2, "ltlock", 0x242, 0644), child, me = S0(39);
    long e = lock_range(fd, 5, 1, 0, 0, &r);
    check("nobody holds a lock on a new file", e == 0 && r.kind == 2, r.kind);
    lock_range(fd, 6, 1, 100, 100, 0);
    child = S0(57);
    if (!child) {
        int good = lock_range(fd, 6, 1, 150, 10, 0) == -11 && lock_range(fd, 6, 1, 200, 10, 0) == 0 && lock_range(fd, 6, 0, 0, 100, 0) == 0;
        lock_range(fd, 5, 0, 0, 0, &r);
        S1(60, good && r.kind == 1 && r.start == 100 && r.length == 100 && r.pid == me ? 7 : 1);
    }
    e = status_of(child);
    check("fcntl locks keep another program out", e == 7 << 8, e);
    lock_range(fd, 6, 2, 120, 20, 0);
    child = S0(57);
    if (!child) S1(60, lock_range(fd, 6, 1, 120, 20, 0) == 0 && lock_range(fd, 6, 1, 119, 1, 0) == -11 && lock_range(fd, 6, 1, 140, 1, 0) == -11 ? 7 : 1);
    e = status_of(child);
    check("unlocking the middle leaves both ends", e == 7 << 8, e);
    child = S0(57);
    if (!child) S1(60, lock_range(fd, 7, 1, 100, 1, 0) == 0 ? 7 : 1); /* waits */
    long nap[2] = {0, 60000000};
    S2(35, nap, 0);
    long other = S3(2, "ltlock", 0, 0);
    S1(3, other); /* closing any opening of the file drops all locks of the program (POSIX) */
    e = status_of(child);
    check("a waiting program gets the lock when it is given back", e == 7 << 8, e);
    other = S3(2, "ltlock", 2, 0);
    check("flock belongs to one opening", S2(73, fd, 2) == 0 && S2(73, other, 6) == -11 && S2(73, fd, 8) == 0 && S2(73, other, 5) == 0 && S2(73, fd, 5) == 0 && S2(73, fd, 6) == -11, 0);
    S1(3, other);
    check("and goes away with it", S2(73, fd, 6) == 0, 0);
    S1(3, fd), S1(87, "ltlock");
}

static void socket_tests(void) {
    static u8 data[65536], back[65536];
    int door = S3(41, 2, 1, 0);
    check("socket, bind and listen", door >= 0 && S3(49, door, address(0), 16) == 0 && S2(50, door, 8) == 0 && port_of(door) > 0, door);
    int port = port_of(door);
    S3(72, door, 4, 0x800);
    long r = S4(288, door, 0, 0, 0);
    check("accept without a visitor gives EAGAIN", r == -11, r);
    S3(72, door, 4, 0);
    long pid = S0(57);
    if (pid == 0) { /* echo server */
        int c = S3(43, door, 0, 0);
        long n;
        while ((n = S6(45, c, data, sizeof data, 0, 0, 0)) > 0) for (long k, at = 0; at < n; at += k) if ((k = S6(44, c, data + at, n - at, 0, 0, 0)) <= 0) S1(231, 1);
        S1(231, n == 0 ? 0 : 2);
    }
    int c = S3(41, 2, 1, 0);
    r = S3(42, c, address(port), 16);
    check("connect to a server in this computer", r == 0, r);
    long bad = 0, total = 0;
    for (int round = 0; round < 32 && r == 0; round++) {
        for (int i = 0; i < 32768; i++) data[i] = (u8)(i * 7 + round);
        for (long k, at = 0; at < 32768; at += k) if ((k = S3(1, c, data + at, 32768 - at)) <= 0) { bad = k; goto done; }
        for (long k, at = 0; at < 32768; at += k, total += k) if ((k = S3(0, c, back + at, 32768 - at)) <= 0) { bad = k; goto done; }
        for (int i = 0; i < 32768; i++) if (back[i] != data[i]) bad++;
    }
done:
    check("1 MB there and back through TCP", bad == 0 && total == 1 << 20, bad ? bad : total);
    S2(48, c, 1);
    check("shutdown ends both sides", S3(0, c, back, 10) == 0 && status_of(pid) == 0, 0);
    S1(3, c);
    S1(3, door);
    c = S3(41, 2, 1, 0);
    r = S3(42, c, address(port), 16);
    check("connecting to a closed port is refused", r == -111, r);
    S1(3, c);
    if (S0(102) != 0) {
        c = S3(41, 2, 1, 0);
        r = S3(49, c, address(80), 16);
        check("ports below 1024 are for the administrator", r == -13, r);
        S1(3, c);
    }
    int a = S3(41, 2, 2, 0), b = S3(41, 2, 2, 0);
    S3(49, a, address(0), 16);
    S3(49, b, address(0), 16);
    u8 from[16]; u32 n = 16;
    r = S6(44, a, "ping", 4, 0, address(port_of(b)), 16);
    long got = S6(45, b, back, 100, 0, from, &n);
    check("UDP", r == 4 && got == 4 && back[0] == 'p' && (from[2] << 8 | from[3]) == port_of(a), got);
    long limit[2] = {0, 50000};
    S6(54, b, 1, 20, limit, 16, 0);
    r = S6(45, b, back, 100, 0, 0, 0);
    check("a receive timeout gives EAGAIN", r == -11, r);
    /* IPv6: ::1, a door for both kinds, a door for IPv6 only */
    u8 six[28] = {10}, name[28]; six[23] = 1;
    u8 any[28] = {10};
    door = S3(41, 10, 1, 0);
    r = S3(49, door, any, 28); S2(50, door, 4); n = 28; S3(51, door, name, &n);
    any[2] = six[2] = name[2]; any[3] = six[3] = name[3]; port = name[2] << 8 | name[3];
    c = S3(41, 10, 1, 0);
    long joined = S3(42, c, six, 28); n = 28;
    int guest = S3(43, door, name, &n);
    S3(1, c, "six", 3);
    check("IPv6 to ::1", r == 0 && joined == 0 && n == 28 && name[0] == 10 && name[23] == 1 && S3(0, guest, back, 9) == 3 && back[0] == 's', joined);
    S1(3, c), S1(3, guest);
    c = S3(41, 2, 1, 0); joined = S3(42, c, address(port), 16); n = 28;
    guest = S3(43, door, name, &n);
    check("IPv4 through an IPv6 door (::ffff:127.0.0.1)", joined == 0 && guest >= 0 && name[18] == 0xff && name[19] == 0xff && name[20] == 127 && name[23] == 1, joined);
    S1(3, c), S1(3, guest);
    int four = S3(41, 2, 1, 0);
    check("a door for both keeps IPv4 out of the port", S3(49, four, address(port), 16) == -98, 0);
    S1(3, door);
    int yes = 1;
    door = S3(41, 10, 1, 0); S6(54, door, 41, 26, &yes, 4, 0);
    r = S3(49, door, any, 28); S2(50, door, 4);
    long both = S3(49, four, address(port), 16); S2(50, four, 4);
    check("IPV6_V6ONLY shares the port with IPv4", r == 0 && both == 0, both);
    S1(3, door), S1(3, four);
    int a6 = S3(41, 10, 2, 0), b6 = S3(41, 10, 2, 0);
    u8 own[28] = {10}; own[23] = 1; S3(49, a6, own, 28); n = 28; S3(51, a6, own, &n);
    r = S6(44, b6, "udp6", 4, 0, own, 28);
    got = S6(45, a6, back, 100, 0, 0, 0);
    check("UDP over IPv6", r == 4 && got == 4 && back[3] == '6', got);
    /* an IPv6 UDP socket may be given a plain IPv4 address (glibc tries every address of a name this way) */
    int a4 = S3(41, 2, 2, 0); S3(49, a4, address(0), 16);
    r = S3(42, b6, address(port_of(a4)), 16);
    long mixed = S3(1, b6, "4in6", 4);
    got = S6(45, a4, back, 100, 0, 0, 0);
    check("an IPv6 UDP socket talks to an IPv4 address", r == 0 && mixed == 4 && got == 4 && back[0] == '4', r);
    S1(3, a6), S1(3, b6), S1(3, a4);
    int pair[2];
    r = S4(53, 1, 1, 0, pair);
    S3(1, pair[0], "ab", 2);
    S3(1, pair[1], "cde", 3);
    long x = S3(0, pair[1], back, 9), y = S3(0, pair[0], back, 9);
    S1(3, pair[0]);
    check("socketpair", r == 0 && x == 2 && y == 3 && S3(0, pair[1], back, 9) == 0, r);
    int ep = S1(291, 0), ev = S2(290, 0, 0x800);
    struct { u32 events; u64 data; } __attribute__((packed)) e = {1, 77}, o = {0, 0};
    r = S4(233, ep, 1, ev, &e);
    long none = S4(232, ep, &o, 1, 20);
    pid = S0(57);
    u64 one = 3;
    if (pid == 0) { u64 nap[2] = {0, 50000000}; S2(35, nap, 0); S3(1, ev, &one, 8); S1(231, 0); }
    long some = S4(232, ep, &o, 1, 5000);
    one = 0;
    S3(0, ev, &one, 8);
    check("epoll and eventfd", r == 0 && none == 0 && some == 1 && o.data == 77 && one == 3 && S3(0, ev, &one, 8) == -11, some);
    status_of(pid);
    /* the child closes its copy: the parent goes on watching, until its own last copy is closed */
    pid = S0(57);
    if (pid == 0) { S1(3, ev); S1(231, 0); }
    status_of(pid);
    one = 5;
    S3(1, ev, &one, 8);
    long kept = S4(232, ep, &o, 1, 100);
    int copy = S1(32, ev);
    S1(3, ev);
    long still = S4(232, ep, &o, 1, 0);
    S1(3, copy);
    long over = S4(232, ep, &o, 1, 0);
    check("epoll watches the open file, not the number", kept == 1 && still == 1 && over == 0, kept * 100 + still * 10 + over);
    u64 set[16] = {0}, wait[2] = {0, 30000};
    set[a / 64] |= 1ul << (a % 64);
    r = S6(23, a + 1, set, 0, 0, wait, 0);
    memset(set, 0, sizeof set);
    set[a / 64] |= 1ul << (a % 64);
    long w = S6(23, a + 1, 0, set, 0, 0, 0);
    check("select", r == 0 && w == 1, r);
    r = S3(1, 1, 0x40003F000000, 10);
    check("a pointer to missing memory gives EFAULT", r == -14, r);
    // getpriority gives 20 - nice; a child starts with the value of its parent
    long before = S3(140, 0, 0, 0);
    pid = S3(57, 0, 0, 0);
    if (pid == 0) {
        long same = S3(140, 0, 0, 0) == before, lower = S3(141, 0, 0, 25 - before), now = S3(140, 0, 0, 0), back = S3(141, 0, 0, 20 - before), id = S3(102, 0, 0, 0);
        S3(60, same && lower == 0 && now == before - 5 && (id == 0 ? back == 0 : back == -13) && S3(140, 0, 99999, 0) == -3 && S3(140, 9, 0, 0) == -22 ? 0 : 1, 0, 0);
    }
    long code = status_of(pid);
    // a file in a folder that is closed to us: "no permission", not "no such file" (apt asks this way before it installs a .deb)
    if (S0(102) != 0) {
        S2(83, "/tmp/closed", 0700); // from an earlier run it is still there, and still ours
        S2(90, "/tmp/closed", 0700);
        long f = S3(2, "/tmp/closed/file", 0x42, 0644);
        S1(3, f);
        S2(90, "/tmp/closed", 0);
        long there = S3(2, "/tmp/closed/file", 0, 0), missing = S3(2, "/tmp/closed/other", 0, 0), folder = S3(2, "/tmp/closed/file", 0x10000, 0);
        check("open in a closed folder says no permission", f >= 0 && there == -13 && missing == -13 && folder == -13, there);
        S2(90, "/tmp/closed", 0700);
        S1(87, "/tmp/closed/file");
        S1(84, "/tmp/closed");
        check("open of a file that is not there says so", S3(2, "/tmp/closed/file", 0, 0) == -2 && S3(2, "/tmp/closed", 0x10000, 0) == -2, 0);
    }
    check("nice: a program may only step back, not forward", code == 0 && S3(140, 0, 0, 0) == before, code);
}

__attribute__((used)) static void start(u64 *sp) {
    long argc = sp[0];
    char **argv = (char **)(sp + 1), **envp = argv + argc + 1;
    u64 *aux = (u64 *)envp;
    char *home = 0;
    while (*aux) { char *e = (char *)*aux++; if (e[0] == 'H' && e[1] == 'O' && e[4] == '=') home = e + 5; }
    aux++;
    u64 page = 0, random = 0, phdr = 0;
    for (; aux[0]; aux += 2) { if (aux[0] == 6) page = aux[1]; if (aux[0] == 25) random = aux[1]; if (aux[0] == 3) phdr = aux[1]; }
    check("stack is 16-byte aligned", ((u64)sp & 15) == 0, (long)sp);
    check("argv and environment", argc >= 1 && argv[0][0] && !argv[argc] && home && home[0] == '/', argc);
    check("auxiliary vector", page == 4096 && random && phdr && *(u32 *)phdr <= 7, page);
    if (argc > 1 && same(argv[1], "crash")) *(volatile int *)here((char *)64) = 1;
    if (argc > 1 && same(argv[1], "spin")) for (;;) ;
    if (argc > 1 && same(argv[1], "hang")) { char b[8]; S3(0, 0, b, 8); }
    if (argc > 1) { say("      arguments:"); for (int i = 1; i < argc; i++) { say(" ["); say(argv[i]); say("]"); } say("\n"); }

    if (argc > 1 && same(argv[1], "exec-child")) S1(231, 77);
    if (argc > 1 && same(argv[1], "exec-link")) { char me[300] = {0}; long n = S3(89, "/proc/self/exe", me, 299); S1(231, n > 0 && !same(me, "/tmp/lt-link") ? 78 : 1); }
    char name[390];
    check("uname", S1(63, name) == 0 && same(name, "Linux"), 0);
    register u64 keep __asm__("r12") = 0x1234567890abcdef;
    __asm__ volatile("" : "+r"(keep));
    S0(39);
    __asm__ volatile("" : "+r"(keep));
    check("registers survive a system call", keep == 0x1234567890abcdef, keep);

    /* memory */
    u8 *m = (u8 *)S6(9, 0, 1 << 20, 3, 0x22, -1, 0);
    int zero = (long)m > 0;
    for (int i = 0; zero && i < 1 << 20; i += 511) zero = m[i] == 0;
    check("mmap gives zeroed memory", zero, (long)m);
    memset(m, 0xAA, 1 << 20);
    check("munmap the middle", S2(11, m + 0x40000, 0x40000) == 0 && m[0] == 0xAA && m[0x80000] == 0xAA, 0);
    u8 *hole = (u8 *)S6(9, m + 0x40000, 0x40000, 3, 0x32, -1, 0);
    check("mmap fixed into the hole is zeroed", hole == m + 0x40000 && hole[0] == 0 && hole[0x3FFFF] == 0 && m[0x3FFFF] == 0xAA, (long)hole);
    u8 *reserve = (u8 *)S6(9, 0, 512 << 20, 0, 0x22, -1, 0);
    check("reserve 512 MB without using RAM", (long)reserve > 0 && S3(10, reserve + (256 << 20), 8192, 3) == 0 && reserve[(256 << 20) + 8191] == 0, (long)reserve);
    S2(11, reserve, 512 << 20);
    S2(11, m, 1 << 20);
    long rounds = 0;
    for (; rounds < 300; rounds++) { u8 *p = (u8 *)S6(9, 0, 4 << 20, 3, 0x22, -1, 0); if ((long)p < 0) break; p[5] = 1; S2(11, p, 4 << 20); }
    check("munmap gives memory back (300 x 4 MB)", rounds == 300, rounds);
    u64 b0 = S1(12, 0);
    int grown = S1(12, b0 + 100000) == (long)(b0 + 100000);
    if (grown) memset((void *)b0, 7, 100000);
    S1(12, b0);
    S1(12, b0 + 100000);
    check("brk grows, shrinks and is zeroed again", grown && *(u8 *)(b0 + 50000) == 0, b0);
    check("bad pointer gives EFAULT", S3(1, 1, 0x1000, 5) == -14 && S3(1, 1, -1, 5) == -14, S3(1, 1, 0x1000, 5));

    /* files */
    S2(263, -100, "lt.txt");
    long fd = S4(257, -100, "lt.txt", 0x42 | 0x80, 0640);
    check("create a file", fd == 3, fd);
    check("O_EXCL refuses an existing file", S4(257, -100, "lt.txt", 0xC2, 0640) == -17, 0);
    struct { const char *p; u64 n; } parts[2];
    parts[0].p = here("hello "), parts[0].n = 6; /* a table with ready-made pointers would need a libc to relocate it */
    parts[1].p = here("linux"), parts[1].n = 5;
    check("writev", S3(20, fd, parts, 2) == 11, 0);
    char buffer[4096];
    long copy = S1(32, fd);
    S3(8, copy, 6, 0);
    check("dup shares the position", S3(0, fd, buffer, 100) == 5 && buffer[0] == 'l', 0);
    check("pread does not move", S4(17, fd, buffer, 5, 0) == 5 && buffer[0] == 'h' && S3(8, fd, 0, 1) == 11, 0);
    struct { u64 dev, ino, nlink; u32 mode, uid, gid, pad; u64 rdev; long size; long rest[12]; } st;
    check("fstat", S2(5, fd, &st) == 0 && st.size == 11 && (st.mode & 0170777) == 0100640, st.mode);
    u64 inode = st.ino;
    S1(3, copy);
    S1(3, fd);
    check("newfstatat", S4(262, -100, "lt.txt", &st, 0) == 0 && st.size == 11 && st.ino == inode, st.size);
    u8 *view = (u8 *)S6(9, 0, 4096, 1, 2, S3(2, "lt.txt", 0, 0), 0);
    check("mmap a file", (long)view > 0 && view[6] == 'l' && view[11] == 0, (long)view);
    check("rename over a file", S3(2, "lt2.txt", 0x41, 0644) > 0 && S2(82, "lt.txt", "lt2.txt") == 0 && S2(21, "lt.txt", 0) == -2 && S2(4, "lt2.txt", &st) == 0 && st.size == 11, st.size);
    S2(83, "ltdir", 0755);
    check("chdir and getcwd", S1(80, "ltdir") == 0 && S2(79, buffer, 4096) > 6 && same(buffer + len(buffer) - 6, "/ltdir"), 0);
    S3(2, "a", 0x41, 0644);
    long dir = S3(2, ".", 0x10000, 0), got = S3(217, dir, buffer, 4096), names = 0, found = 0;
    for (long at = 0; at < got; at += *(u16 *)(buffer + at + 16)) { names++; found |= same(buffer + at + 19, "a") && buffer[at + 18] == 8; }
    check("getdents64", names == 3 && found && S3(217, dir, buffer, 4096) == 0, names);
    check("unlink a folder with files is refused", S3(263, -100, "../ltdir", 0x200) == -39, 0);
    S1(87, "a"); S1(80, ".."); 
    check("rmdir", S1(84, "ltdir") == 0, 0);
    check("missing file gives ENOENT", S3(2, "nothing-here", 0, 0) == -2, 0);
    /* shortcuts, second names and dates, as on ext4 */
    check("hard link: two names, one file", S2(86, "lt2.txt", "lt3.txt") == 0 && S2(4, "lt3.txt", &st) == 0 && st.nlink == 2 && st.size == 11, st.nlink);
    u64 first = st.ino;
    check("the other name stays after unlink", S1(87, "lt2.txt") == 0 && S2(4, "lt3.txt", &st) == 0 && st.nlink == 1 && st.ino == first, st.nlink);
    check("symlink and readlink", S2(88, "lt3.txt", "lt4") == 0 && S3(89, "lt4", buffer, 100) == 7 && buffer[6] == 't' && S3(89, "lt3.txt", buffer, 9) == -22, 0);
    check("stat follows a symlink, lstat does not", S2(4, "lt4", &st) == 0 && st.ino == first && S2(6, "lt4", &st) == 0 && (st.mode & 0170000) == 0120000 && st.size == 7, st.mode);
    fd = S3(2, "lt4", 0, 0);
    check("open through a symlink", S3(0, fd, buffer, 100) == 11 && buffer[6] == 'l' && S3(2, "lt4", 0x20000, 0) == -40, fd);
    S1(3, fd);
    S2(88, "loop2", "loop1"), S2(88, "loop1", "loop2");
    check("symlinks in a circle give ELOOP", S3(2, "loop1", 0, 0) == -40, S3(2, "loop1", 0, 0));
    S1(87, "loop1"), S1(87, "loop2");
    long when[4] = { 86400, 0, 1000000000, 0 };
    check("utimensat sets the dates", S4(280, -100, "lt3.txt", when, 0) == 0 && S2(4, "lt3.txt", &st) == 0 && st.rest[2] == 86400 && st.rest[4] == 1000000000, st.rest[4]);
    S1(87, "lt4");
    check("unlink a symlink keeps the file", S2(21, "lt3.txt", 0) == 0 && S2(21, "lt4", 0) == -2, 0);
    fd = S3(2, "tmp1", 0x42, 0600);
    S3(1, fd, "x", 1), S1(87, "tmp1"), S3(1, fd, "y", 1);
    check("a deleted open file still works and leaves nothing", S4(17, fd, buffer, 9, 0) == 2 && S1(3, fd) == 0 && S2(21, "tmp1", 0) == -2, 0);
    S1(87, "lt3.txt");
    /* one file, opened twice: both see the same bytes at once, as with the page cache of Linux */
    fd = S3(2, "lt5", 0x42, 0644);
    long fd2 = S3(2, "lt5", 2, 0), fd3 = S3(2, "lt5", 0x401, 0);
    S3(1, fd, "abcdef", 6);
    check("a second open sees a write at once", S3(0, fd2, buffer, 100) == 6 && buffer[5] == 'f' && S2(5, fd2, &st) == 0 && st.size == 6, st.size);
    S3(1, fd3, "gh", 2), S3(1, fd, "ij", 2), S3(1, fd3, "kl", 2);
    check("O_APPEND always writes at the end", S4(17, fd2, buffer, 100, 0) == 10 && buffer[6] == 'i' && buffer[8] == 'k', st.size);
    check("shrink and grow gives zeros", S2(77, fd, 3) == 0 && S2(77, fd, 200000) == 0 && S4(17, fd2, buffer, 100, 0) == 100 && buffer[2] == 'c' && buffer[3] == 0 && buffer[99] == 0 && S4(17, fd2, buffer, 100, 199990) == 10, 0);
    check("truncate by name", S2(76, "lt5", 7) == 0 && S2(5, fd2, &st) == 0 && st.size == 7 && S2(76, "lt5", 200000) == 0 && S2(76, "no such file", 1) == -2, st.size);
    S0(162);
    check("the same after saving it", S4(17, fd2, buffer, 100, 0) == 100 && buffer[2] == 'c' && buffer[3] == 0, 0);
    check("a hole of 3 GB costs nothing", S4(18, fd, "end", 3, 3L << 30) == 3 && S2(5, fd, &st) == 0 && st.size == (3L << 30) + 3 && S4(17, fd2, buffer, 100, 3L << 30) == 3 && buffer[2] == 'd' && S4(17, fd2, buffer, 9, 1L << 30) == 9 && buffer[8] == 0, st.size);
    S1(3, fd), S1(3, fd2), S1(3, fd3), S1(87, "lt5");
    if (S0(102) != 0) check("other people's secrets stay closed", S3(2, "/etc/shadow", 0, 0) == -13, S3(2, "/etc/shadow", 0, 0));

    /* pipes, devices, time */
    int ends[2];
    S1(22, ends);
    S3(1, ends[1], "pipe", 4);
    check("pipe", S3(0, ends[0], buffer, 100) == 4 && buffer[3] == 'e', 0);
    S1(3, ends[1]);
    check("closed pipe reads as the end", S3(0, ends[0], buffer, 100) == 0, 0);
    long null = S3(2, "/dev/null", 2, 0);
    check("/dev/null", S3(1, null, "x", 1) == 1 && S3(0, null, buffer, 9) == 0, 0);
    u64 r1 = 0, r2 = 0, t1[2], t2[2], nap[2] = {0, 50000000};
    check("getrandom", S3(318, &r1, 8, 0) == 8 && S3(318, &r2, 8, 0) == 8 && r1 != r2, 0);
    S2(228, 1, t1); S2(35, nap, 0); S2(228, 1, t2);
    long ms = (long)(t2[0] - t1[0]) * 1000 + ((long)t2[1] - (long)t1[1]) / 1000000;
    check("nanosleep 50 ms", ms >= 50 && ms < 200, ms);
    S2(228, 0, t1);
    check("the date is sensible", t1[0] > 1700000000, t1[0]);
    u64 tls[2] = {(u64)tls, 0x55};
    S2(158, 0x1002, tls);
    S0(24);
    u64 v; __asm__ volatile("mov %%fs:8, %0" : "=r"(v));
    check("thread pointer (fs)", v == 0x55, v);
    double x = 1.5;
    for (int i = 0; i < 200; i++) { x = x * 1.01 + 0.25; if (i % 50 == 0) S2(35, nap, 0); }
    check("floating point survives sleeping", x > 168.8 && x < 169.0, (long)x);
    check("unknown system call gives ENOSYS", S0(999) == -38, 0);
    S2(228, 1, t1);
    for (int i = 0; i < 100000; i++) S0(102);
    S2(228, 1, t2);
    say("      one system call takes about ");
    number(((long)(t2[0] - t1[0]) * 1000000000 + (long)t2[1] - (long)t1[1]) / 100000);
    say(" ns\n");
    /* processes */
    volatile int mine = 5;
    long pid = S0(57);
    if (pid == 0) { mine = 9; S1(231, mine == 9 && S0(110) > 1 ? 42 : 1); }
    check("fork, exit and wait4", pid > 0 && status_of(pid) == 42 << 8 && mine == 5, pid);
    check("no children left gives ECHILD", S4(61, -1, 0, 0, 0) == -10, 0);
    S1(22, ends);
    pid = S0(57);
    if (pid == 0) { S1(3, ends[0]); for (int i = 0; i < 300; i++) S3(1, ends[1], buffer, 1000); S1(231, 0); }
    S1(3, ends[1]);
    long total = 0, part;
    while ((part = S3(0, ends[0], buffer, 4096)) > 0) total += part;
    check("300 KB from a child through a pipe", total == 300000 && status_of(pid) == 0, total);
    S1(3, ends[0]);
    if (argv[0][0] == '/' || argv[0][0] == '.') { /* exec needs a file to start: only when run as ./FILE */
        pid = S0(57);
        if (pid == 0) { const char *a[3] = {argv[0], "exec-child", 0}; S3(59, argv[0], a, envp); S1(231, 1); }
        check("exec a new program", status_of(pid) == 77 << 8, 0);
        char me[300] = {0}; /* started through a link, a program must still learn where it really is (Discord looks for its files there) */
        S3(89, "/proc/self/exe", me, 299);
        S1(87, "/tmp/lt-link");
        long linked = S2(88, me, "/tmp/lt-link"), st;
        pid = S0(57);
        if (pid == 0) { const char *a[3] = {here("/tmp/lt-link"), here("exec-link"), 0}; S3(59, "/tmp/lt-link", a, envp); S1(231, 2); }
        st = status_of(pid);
        S1(87, "/tmp/lt-link");
        check("/proc/self/exe is the program, not the link to it", linked == 0 && st == 78 << 8, st >> 8);
    }
    pid = S0(57);
    if (pid == 0) { S3(59, "/no/such/program", argv, envp); S1(231, 3); }
    check("exec of a missing file returns", status_of(pid) == 3 << 8, 0);
    pid = S0(57);
    if (pid == 0) { *(volatile int *)here((char *)64) = 1; }
    check("a crash in the child is reported as SIGSEGV", status_of(pid) == 11, 0);
    pid = S0(57);
    if (pid == 0) for (;;) ;
    S2(35, nap, 0);
    S2(62, pid, 15);
    check("kill stops a child that never sleeps", status_of(pid) == 15, 0);
    handle(10, (void *)here((char *)on_signal), 0);
    double before = 3.25;
    __asm__ volatile("" : "+x"(before));
    keep = 0x1111222233334444;
    __asm__ volatile("" : "+r"(keep));
    S2(62, S0(39), 10);
    __asm__ volatile("" : "+r"(keep), "+x"(before));
    check("a signal handler runs and everything is restored", caught == 10 && keep == 0x1111222233334444 && before == 3.25, caught);
    u64 block = 1 << 9;
    S4(14, 0, &block, 0, 8);
    S2(62, S0(39), 10);
    int held = caught_twice == 1;
    S4(14, 1, &block, 0, 8);
    check("a blocked signal waits", held && caught_twice == 2, caught_twice);
    long self = S0(39);
    pid = S0(57);
    if (pid == 0) { S2(35, nap, 0); S2(62, self, 10); S1(231, 0); }
    u64 longer[2] = {5, 0};
    S2(228, 1, t1);
    long nr = S2(35, longer, 0);
    S2(228, 1, t2);
    check("a signal interrupts sleeping", nr == -4 && t2[0] - t1[0] < 3 && status_of(pid) == 0, nr);
    handle(14, (void *)here((char *)on_signal), 0);
    long every[4] = {0, 50000, 0, 50000};
    int rings = caught_twice;
    S3(38, 0, every, 0);
    for (int i = 0; i < 3; i++) S0(34);
    memset(every, 0, sizeof every);
    S3(38, 0, every, 0);
    check("setitimer rings three times", caught == 14 && caught_twice == rings + 3, caught_twice - rings);
    pid = S0(57);
    if (pid == 0) { handle(14, 0, 0); S1(37, 1); for (;;) ; }
    check("alarm ends a program that never sleeps", status_of(pid) == 14, 0);
    handle(17, (void *)1, 0);
    int forks = 0;
    for (; forks < 200; forks++) { pid = S0(57); if (pid == 0) S1(231, 0); if (pid < 0) { S2(35, nap, 0); forks--; } }
    check("200 forks", forks == 200, forks);
    handle(17, 0, 0);
    {
        long kids[3];
        int good = 0;
        for (int i = 0; i < 3; i++) if (!(kids[i] = S0(57))) S1(60, stack_rounds(150) ? 0 : 1);
        good = stack_rounds(150);
        for (int i = 0; i < 3; i++) good += status_of(kids[i]) == 0;
        check("the stack grows and shrinks in four programs at once", good == 4, good);
    }
    thread_tests();
    unix_tests();
    window_tests();
    cage_tests();
    fd_tests();
    memory_tests();
    lock_tests();
    socket_tests();
    say(failed ? "SOME TESTS FAILED\n" : "all Linux tests passed\n");
    S1(231, failed ? 1 : 0);
}

ENTRY
