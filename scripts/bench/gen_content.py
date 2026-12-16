"""Tree of real-content files for the duplicate benchmark (FP_BENCH_DUPES=1): N files, about a
third are copies of another file, some same-size near-copies (differ only at
the end). Sizes 10 KB to 4 MB. Usage: gen_content.py OUT N"""
import os, random, sys
out, n = sys.argv[1], int(sys.argv[2]); random.seed(7)
os.makedirs(out, exist_ok=True)
made = []
for i in range(n):
    d = os.path.join(out, f"dir{i // 100}"); os.makedirs(d, exist_ok=True)
    p = os.path.join(d, f"file{i}.bin")
    r = random.random()
    if made and r < 0.33:
        body = open(random.choice(made), "rb").read()            # exact copy
    elif made and r < 0.40:
        body = bytearray(open(random.choice(made), "rb").read()); body[-1] ^= 1  # near copy
    else:
        body = os.urandom(random.choice([10_000, 50_000, 300_000, 1_000_000, 4_000_000]))
    open(p, "wb").write(body); made.append(p)
print(out, n)
