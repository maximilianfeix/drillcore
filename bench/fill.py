"""Fill one layer: fill.py DIR FILES BLOB_MB SEED"""
import os, random, sys
d, n, mb, seed = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
r = random.Random(seed)
for i in range(n):
    p = f"{d}/pkg{i//400:04d}/lib/node_{i%20}"; 
    if i % 400 < 20: os.makedirs(p, exist_ok=True)
    with open(f"{p}/file_{i}.js", "wb") as f: f.write(r.randbytes(r.randint(100, 3000)))
os.makedirs(d, exist_ok=True)
for b in range(mb // 250):
    with open(f"{d}/model_{b}.bin", "wb") as f:
        for _ in range(250): f.write(r.randbytes(1 << 20))
