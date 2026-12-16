"""Synthetic folder tree for the scan benchmark (see docs/PERFORMANCE.md).
Usage: gen_tree.py OUT N [--small]
~100 files per folder, 3 levels, realistic names and extensions. Sizes are
0-8 MB, made by truncate (sparse on APFS/ext4, so almost no disk is used).
--small keeps every file under 4 KB, for filesystems or CI disks where
truncate would really allocate the space.
"""
import os, random, sys
out, n = sys.argv[1], int(sys.argv[2])
small = "--small" in sys.argv[3:]
random.seed(n)
exts = ["pdf","docx","xlsx","jpg","png","heic","mov","mp4","mp3","zip","dmg","json","txt","csv","rs","ts","psd","key"]
words = ["Invoice","Report","Screenshot","IMG","Final","Draft","Budget","Notes","Meeting","Photo","Scan","Export","Backup","Résumé","Q3"]
os.makedirs(out, exist_ok=True)
made = 0; d = 0
while made < n:
    a, b, c = d // 400, (d // 20) % 20, d % 20
    folder = os.path.join(out, f"Area {a}", f"Project {b:02d}", f"Batch {c:02d}")
    os.makedirs(folder, exist_ok=True)
    for i in range(min(100, n - made)):
        name = f"{random.choice(words)} {d}-{i} {random.randint(1,9999)}.{random.choice(exts)}"
        p = os.path.join(folder, name)
        with open(p, "wb") as f:
            sizes = [0, 512, 1024, 2048, 3000] if small else [0, 512, 4096, 65536, 300_000, 2_000_000, 8_000_000]
            f.truncate(random.choice(sizes) + random.randint(0, 1000))
        made += 1
    d += 1
print(out, made, "files", d, "folders")
