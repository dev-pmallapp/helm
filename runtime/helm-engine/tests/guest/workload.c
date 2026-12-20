// Integer guest workload shared by the jit_mips benchmark and the JIT
// differential tests: sort, table CRC, copy, list walk and an ALU loop.
// Build with ./build.sh; the binaries are checked in so that neither CI nor a
// developer needs an AArch64 toolchain.
typedef unsigned char u8;
typedef unsigned int u32;
typedef unsigned long u64;

#define N 2048
#define BUF 8192

struct node {
    struct node *next;
    u64 v;
};

static u32 tab[256], arr[N];
static u8 src[BUF], dst[BUF];
static struct node nodes[512];
volatile u64 sink;

__attribute__((noinline)) static u32 crc(const u8 *p, u64 n)
{
    u32 c = ~0u;
    while (n--)
        c = tab[(c ^ *p++) & 255] ^ (c >> 8);
    return ~c;
}

__attribute__((noinline)) static void copy(u8 *d, const u8 *s, u64 n)
{
    for (u64 i = 0; i < n; i += 8) {
        __asm__ volatile("" ::: "memory"); // keep this loop from becoming memcpy
        *(u64 *)(d + i) = *(const u64 *)(s + i);
    }
}

__attribute__((noinline)) static void sort(u32 *a, long l, long r)
{
    if (l >= r)
        return;
    u32 p = a[(l + r) >> 1];
    long i = l, j = r;
    while (i <= j) {
        while (a[i] < p)
            i++;
        while (a[j] > p)
            j--;
        if (i <= j) {
            u32 t = a[i];
            a[i++] = a[j];
            a[j--] = t;
        }
    }
    sort(a, l, j);
    sort(a, i, r);
}

__attribute__((noinline)) static u64 walk(const struct node *n)
{
    u64 s = 0;
    for (; n; n = n->next)
        s += n->v;
    return s;
}

__attribute__((noinline)) static u64 mix(u64 x)
{
    for (int i = 0; i < 2000; i++) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    return x;
}

static void init(void)
{
    for (u32 i = 0; i < 256; i++) {
        u32 c = i;
        for (int k = 0; k < 8; k++)
            c = (c & 1) ? 0xEDB88320u ^ (c >> 1) : c >> 1;
        tab[i] = c;
    }
    for (int i = 0; i < 512; i++) {
        nodes[i].v = i;
        nodes[i].next = i < 511 ? &nodes[i + 1] : 0;
    }
    for (u64 i = 0; i < BUF; i++)
        src[i] = (u8)(i * 31);
}

// Run `reps` rounds, or forever when `reps` is 0.
void guest_main(u64 reps)
{
    init();
    for (u64 n = 0; reps == 0 || n < reps; n++) {
        u32 r = 12345;
        for (int i = 0; i < N; i++) {
            r = r * 1103515245u + 12345;
            arr[i] = r;
        }
        sort(arr, 0, N - 1);
        sink += crc(src, BUF);
        copy(dst, src, BUF);
        sink += walk(nodes);
        sink += mix(sink | 1);
    }
}
