/* SPDX-License-Identifier: MIT */
/*
 * Measure the iBoot-loaded dual-ASC GPU firmware __TEXT (gfx-asc + gfx1-asc)
 * and identify known builds for /chosen/aura,windows-gpu-fw-v1.
 * See docs/windows-gpu-fw.md for the wire format and digest semantics.
 */
#include "windows_gpu_fw.h"

#include "adt.h"
#include "exception.h"
#include "malloc.h"
#include "string.h"
#include "utils.h"

#define GPU_FW_MAX_TEXT_SIZE (16U << 20)

struct t8142_gpu_fw_build {
    u32 build;
    u32 text_size;
    u32 entropy[2][2];
    u32 fill[8][2];
    u8 sha[32];
};

static const struct t8142_gpu_fw_build t8142_gpu_fw_builds[] = {
    {T8142_GPU_FW_26B123,
     0x9c000,
     {{0x49d54, 0x49e37}, {0x997e4, 0x998c7}},
     {{0x224, 4},
      {0x23c, 8},
      {0x49614, 0x740},
      {0x49d54, 0x231},
      {0x50224, 4},
      {0x5023c, 8},
      {0x990a4, 0x740},
      {0x997e4, 0x231}},
     {0xe3, 0xab, 0x32, 0x7b, 0x73, 0x1b, 0xf2, 0xf1, 0x74, 0x9b, 0x04,
      0x44, 0x1f, 0x5c, 0xb5, 0xab, 0xfc, 0x23, 0xf3, 0x41, 0xc3, 0x99,
      0x72, 0x8e, 0x2c, 0xb4, 0x6f, 0x68, 0xb1, 0x7a, 0x39, 0xb9}},
};

extern void aura_sha256(const void *data, size_t size, u8 digest[32]);

/* A role's __TEXT from its ASC node's first segment-ranges entry, named __TEXT. */
static bool gpu_fw_read_text_range(const char *path, u64 *phys, u32 *size)
{
    int node = adt_path_offset(adt, path);
    u32 len = 0;
    const struct adt_segment_ranges *seg =
        node < 0 ? NULL : adt_getprop(adt, node, "segment-ranges", &len);
    if (!seg || len < sizeof(*seg) || len % sizeof(*seg))
        return false;
    const char *names = adt_getprop(adt, node, "segment-names", &len);
    if (!names || len < 6 || memcmp(names, "__TEXT", 6) || (len > 6 && names[6] != ';' && names[6] != '\0'))
        return false;
    *phys = seg[0].phys;
    *size = seg[0].size;
    return *phys && *size && !(*phys & (SZ_16K - 1));
}

bool hv_windows_gpu_fw_measure(struct windows_gpu_fw *fw)
{
    u64 gfx = 0, gfx1 = 0;
    u32 gfx_size = 0, gfx1_size = 0;

    if (!fw)
        return false;
    memset(fw, 0, sizeof(*fw));
    if (!gpu_fw_read_text_range("/arm-io/gfx-asc", &gfx, &gfx_size) ||
        !gpu_fw_read_text_range("/arm-io/gfx1-asc", &gfx1, &gfx1_size) ||
        gfx1 != gfx + gfx_size || gfx_size + gfx1_size < gfx_size ||
        gfx_size + gfx1_size > GPU_FW_MAX_TEXT_SIZE) {
        printf("HV: GPU firmware: no contiguous gfx/gfx1 __TEXT in the ADT\n");
        return false;
    }
    fw->text_phys = gfx;
    fw->text_size = gfx_size + gfx1_size;

    u8 *raw = malloc(fw->text_size);
    u8 *work = malloc(fw->text_size);
    if (!raw || !work) {
        printf("HV: GPU firmware: no memory for 0x%x byte copy\n", fw->text_size);
        free(work);
        free(raw);
        return false;
    }

    enum exc_guard_t guard = exc_guard;
    int faults = exc_count;
    exc_guard = GUARD_MARK | GUARD_SILENT;
    memcpy(raw, (const void *)gfx, fw->text_size);
    exc_guard = guard;
    if (exc_count != faults) {
        printf("HV: GPU firmware: __TEXT 0x%lx+0x%x faulted\n", gfx, fw->text_size);
        free(work);
        free(raw);
        return false;
    }

    /* Without a known build match, fw->digest stays the raw unnormalized SHA-256. */
    aura_sha256(raw, fw->text_size, fw->digest);

    for (size_t b = 0; b < ARRAY_SIZE(t8142_gpu_fw_builds); b++) {
        const struct t8142_gpu_fw_build *k = &t8142_gpu_fw_builds[b];
        static const char tags[2][4] = {"GKTS", "ECAP"};
        bool records = k->text_size == fw->text_size;

        for (int r = 0; records && r < 2; r++) {
            for (int t = 0; records && t < 2; t++) {
                u32 off = k->entropy[r][t];
                records = off <= fw->text_size && fw->text_size - off >= 16 &&
                          !memcmp(raw + off, tags[t], 4) && raw[off + 4] == 8 && !raw[off + 5] &&
                          !raw[off + 6] && !raw[off + 7];
            }
        }
        if (!records)
            continue;

        /* Normalize on a fresh copy of raw so later entries and fallback digest stay pristine. */
        memcpy(work, raw, fw->text_size);
        for (int r = 0; r < 2; r++)
            for (int t = 0; t < 2; t++)
                memset(work + k->entropy[r][t] + 8, 0, 8);
        for (int i = 0; i < 8; i++) {
            u32 off = k->fill[i][0];
            u32 len = k->fill[i][1];
            if (off <= fw->text_size && len <= fw->text_size - off)
                memset(work + off, 0, len);
        }

        u8 cand[32];
        aura_sha256(work, fw->text_size, cand);
        if (!memcmp(cand, k->sha, sizeof(cand))) {
            fw->build = k->build;
            memcpy(fw->digest, cand, sizeof(fw->digest));
            break;
        }
    }

    free(work);
    free(raw);

    printf("HV: GPU firmware __TEXT 0x%lx+0x%x build 0x%x, digest ", fw->text_phys, fw->text_size,
           fw->build);
    for (int i = 0; i < 32; i++)
        printf("%02x", fw->digest[i]);
    printf("\n");
    return true;
}

/*
 * A writable copy of the ADT is walked here, never through adt_*(): those read the global ADT
 * whatever buffer they are given (rust/src/adt.rs ignores its dt argument), so an offset or a
 * write through them lands in Aura's own ADT, not in the copy.
 */
#define GADT_PROP_HDR  36u
#define GADT_SIZE_MASK 0x7fffffffu

static bool gadt_prop(const u8 *buf, size_t size, size_t off, u32 *len, size_t *next)
{
    u32 sz;
    if (off > size || size - off < GADT_PROP_HDR)
        return false;
    memcpy(&sz, buf + off + 32, sizeof(sz));
    sz &= GADT_SIZE_MASK;
    if (sz > 0xfffff || size - off - GADT_PROP_HDR < ALIGN_UP(sz, 4u))
        return false;
    *len = sz;
    *next = off + GADT_PROP_HDR + ALIGN_UP(sz, 4u);
    return true;
}

static bool gadt_hdr(const u8 *buf, size_t size, size_t off, struct adt_node_hdr *hdr)
{
    if (off > size || size - off < sizeof(*hdr))
        return false;
    memcpy(hdr, buf + off, sizeof(*hdr));
    return hdr->property_count < 0x1000 && hdr->child_count < 0x1000;
}

/* The end of the node at off, children included. */
static bool gadt_node_end(const u8 *buf, size_t size, size_t off, size_t *end, int depth)
{
    struct adt_node_hdr hdr;
    if (depth > 32 || !gadt_hdr(buf, size, off, &hdr))
        return false;
    size_t p = off + sizeof(hdr);
    for (u32 i = 0; i < hdr.property_count; i++) {
        u32 len;
        if (!gadt_prop(buf, size, p, &len, &p))
            return false;
    }
    for (u32 i = 0; i < hdr.child_count; i++)
        if (!gadt_node_end(buf, size, p, &p, depth + 1))
            return false;
    *end = p;
    return true;
}

/* The value of property name of the node at off in buf, or NULL. */
static u8 *gadt_find_prop(u8 *buf, size_t size, size_t off, const char *name, u32 *lenp)
{
    struct adt_node_hdr hdr;
    size_t nlen = strlen(name);
    if (nlen >= 32 || !gadt_hdr(buf, size, off, &hdr))
        return NULL;
    size_t p = off + sizeof(hdr);
    for (u32 i = 0; i < hdr.property_count; i++) {
        size_t next;
        u32 len;
        if (!gadt_prop(buf, size, p, &len, &next))
            return NULL;
        if (!memcmp(buf + p, name, nlen) && buf[p + nlen] == 0) {
            if (lenp)
                *lenp = len;
            return buf + p + GADT_PROP_HDR;
        }
        p = next;
    }
    return NULL;
}

int hv_windows_gadt_path(u8 *buf, size_t size, const char *path, int *parentp)
{
    size_t node = 0;
    int parent = -1;
    const char *s = path;

    while (*s == '/')
        s++;
    while (*s) {
        size_t seg = 0;
        while (s[seg] && s[seg] != '/')
            seg++;
        struct adt_node_hdr hdr;
        if (!gadt_hdr(buf, size, node, &hdr))
            return -1;
        size_t p = node + sizeof(hdr);
        for (u32 i = 0; i < hdr.property_count; i++) {
            u32 len;
            if (!gadt_prop(buf, size, p, &len, &p))
                return -1;
        }
        bool found = false;
        for (u32 i = 0; i < hdr.child_count && !found; i++) {
            u32 len = 0;
            const u8 *nm = gadt_find_prop(buf, size, p, "name", &len);
            if (nm && len > seg && !memcmp(nm, s, seg) && nm[seg] == 0) {
                parent = (int)node;
                node = p;
                found = true;
            } else if (!gadt_node_end(buf, size, p, &p, 0)) {
                return -1;
            }
        }
        if (!found)
            return -1;
        s += seg;
        while (*s == '/')
            s++;
    }
    if (parentp)
        *parentp = parent;
    return (int)node;
}

bool hv_windows_gadt_remove(u8 *buf, size_t *size, const char *path)
{
    int parent;
    int node = hv_windows_gadt_path(buf, *size, path, &parent);
    size_t end;
    struct adt_node_hdr phdr;
    if (node <= 0 || parent < 0 || !gadt_node_end(buf, *size, (size_t)node, &end, 0) ||
        !gadt_hdr(buf, *size, (size_t)parent, &phdr) || !phdr.child_count)
        return false;
    memmove(buf + node, buf + end, *size - end);
    memset(buf + *size - (end - node), 0, end - node);
    *size -= end - node;
    phdr.child_count--;
    memcpy(buf + parent, &phdr, sizeof(phdr));
    return true;
}

/*
 * Drop the string str from the string-list property prop of every child of parent_path whose
 * name starts with prefix (the launcher's dfp-endpoints edit for a hidden Type-C port).
 */
u32 hv_windows_gadt_drop_string(u8 *buf, size_t *size, const char *parent_path,
                                const char *prefix, const char *prop, const char *str)
{
    int parent = hv_windows_gadt_path(buf, *size, parent_path, NULL);
    struct adt_node_hdr hdr;
    u32 dropped = 0;
    size_t slen = strlen(str) + 1;
    if (parent < 0 || !gadt_hdr(buf, *size, (size_t)parent, &hdr))
        return 0;
    size_t p = (size_t)parent + sizeof(hdr);
    for (u32 i = 0; i < hdr.property_count; i++) {
        u32 len;
        if (!gadt_prop(buf, *size, p, &len, &p))
            return dropped;
    }
    for (u32 c = 0; c < hdr.child_count; c++) {
        u32 nlen = 0, vlen = 0;
        const u8 *nm = gadt_find_prop(buf, *size, p, "name", &nlen);
        u8 *val = gadt_find_prop(buf, *size, p, prop, &vlen);
        if (nm && val && nlen > strlen(prefix) && !memcmp(nm, prefix, strlen(prefix))) {
            for (u32 off = 0; off < vlen;) {
                size_t l = strnlen((const char *)val + off, vlen - off) + 1;
                if (l == slen && !memcmp(val + off, str, slen)) {
                    u32 new_len = vlen - (u32)slen;
                    size_t old_span = ALIGN_UP(vlen, 4u), new_span = ALIGN_UP(new_len, 4u);
                    size_t val_off = (size_t)(val - buf);
                    memmove(val + off, val + off + slen, vlen - off - slen);
                    memset(val + new_len, 0, old_span - new_len);
                    size_t tail = val_off + old_span;
                    memmove(buf + val_off + new_span, buf + tail, *size - tail);
                    memset(buf + *size - (old_span - new_span), 0, old_span - new_span);
                    *size -= old_span - new_span;
                    memcpy(val - 4, &new_len, sizeof(new_len));
                    vlen = new_len;
                    dropped++;
                    continue;
                }
                off += (u32)l;
            }
        }
        if (!gadt_node_end(buf, *size, p, &p, 0))
            return dropped;
    }
    return dropped;
}

bool hv_windows_adt_set_or_insert(u8 *buf, size_t *size, size_t capacity, const char *path,
                                  const char *name, const void *val, u32 val_len)
{
    int node = hv_windows_gadt_path(buf, *size, path, NULL);
    if (node < 0)
        return false;

    u32 existing_len = 0;
    u8 *existing = gadt_find_prop(buf, *size, (size_t)node, name, &existing_len);
    if (existing) {
        if (existing_len != val_len)
            return false;
        memcpy(existing, val, val_len);
        return true;
    }

    u32 rec_len = GADT_PROP_HDR + ALIGN_UP(val_len, 4u);
    if (*size + rec_len > capacity)
        return false;

    size_t insert_off = (size_t)node + sizeof(struct adt_node_hdr);
    memmove(buf + insert_off + rec_len, buf + insert_off, *size - insert_off);
    memset(buf + insert_off, 0, rec_len);
    size_t nlen = strlen(name);
    if (nlen >= 32)
        nlen = 31;
    memcpy(buf + insert_off, name, nlen);
    memcpy(buf + insert_off + 32, &val_len, 4);
    if (val_len)
        memcpy(buf + insert_off + GADT_PROP_HDR, val, val_len);

    struct adt_node_hdr hdr;
    memcpy(&hdr, buf + node, sizeof(hdr));
    hdr.property_count += 1;
    memcpy(buf + node, &hdr, sizeof(hdr));
    *size += rec_len;
    return true;
}
