"""Compares builds of Teto by running the same ARM code with each, in turn, in a running Android.
  python bench.py <adb address> <build.so> [<build.so> ...]
Give a build as `file.so,NAME=value` to set something for it, such as BERBERIS_LINK_REGIONS=0."""
import os,statistics,subprocess,sys
sys.path.insert(0,os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from paths import HERE,WORK,NDK,ADB
ROUNDS,LOOPS,THERE=5,60000,'/data/local/tmp/teto-bench'
def adb(*a): return subprocess.run([ADB,'-s',sys.argv[1],*a],check=True,capture_output=True,text=True).stdout
def main():
    if len(sys.argv)<3: sys.exit(__doc__)
    out=WORK+'/bench-out'; os.makedirs(out,exist_ok=True); inc=WORK+'/ext/nativebridge/include'
    for c in ([sys.executable,HERE+'/bench/gen.py',out+'/bench.c'],
              [NDK+'/bin/clang.exe','--target=aarch64-linux-android33','-O2','-shared','-fPIC','-fvisibility=hidden','-o',out+'/libbench.so',out+'/bench.c'],
              [NDK+'/bin/clang++.exe','--target=x86_64-linux-android36','-std=c++20','-O2','-static-libstdc++','-I'+inc,'-I'+inc+'/nativebridge','-o',out+'/run',HERE+'/bench/run.cc','-ldl']):
        subprocess.run(c,check=True)
    builds=[b.split(',') for b in sys.argv[2:]]; times=[{} for _ in builds]; answers={}
    try:
        for i,b in enumerate(builds):
            adb('shell',f'mkdir -p {THERE}/{i}'); adb('push',b[0],f'{THERE}/{i}/libberberis_arm64.so')
        adb('push',out+'/libbench.so',out+'/run',THERE); adb('shell',f'chmod 755 {THERE}/run')
        for _ in range(ROUNDS):
            for i,b in enumerate(builds):
                for line in adb('shell',f"cd {THERE}; BERBERIS_GEARUP_MIN_INSNS=6 {' '.join(b[1:])} ./run {THERE}/{i}/libberberis_arm64.so {THERE}/libbench.so {LOOPS}").splitlines():
                    size,time,answer=line.split(); times[i].setdefault(int(size),[]).append(float(time))
                    if answers.setdefault(size,answer)!=answer: sys.exit(f'{b[0]} computes something else with {size} functions')
    finally: adb('shell','rm -rf '+THERE)
    for size in times[0]:
        first=statistics.median(times[0][size])
        for b,t in zip(sys.argv[2:],times):
            m=statistics.median(t[size]); print(f'{size:5} functions {m:8.1f} ms {(m/first-1)*100:+6.1f}%  {b}')
main()
