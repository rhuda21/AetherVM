"""Writes an ARM library shaped like the code of a big game: thousands of small functions with branches,\nthat call each other directly and through pointers. The same every time."""
import random,sys
random.seed(7); N=6000
o=['#include <stdint.h>','typedef uint64_t u;','typedef u(*F)(u,u*);','extern F tab[];']
for i in range(N): o.append(f'__attribute__((noinline)) u f{i}(u x,u*m);')
for i in range(N):
    # groups of 64 call inside their group, so a small run stays small; only to higher numbers
    g=i//64*64; hi=[j for j in range(i+1,min(g+64,N))]
    b=[f'x=x*{random.randrange(3,99,2)}+m[x>>{random.randrange(50,58)}&63];']
    for _ in range(random.randrange(1,4)):
        c=random.choice([f'x&{1<<random.randrange(8)}',f'(int64_t)x>(int64_t)m[{random.randrange(64)}]',f'(x&255)<{random.randrange(20,230)}'])
        b.append(f'if({c})x^=x>>{random.randrange(5,30)};else{{x+=m[{random.randrange(64)}];m[{random.randrange(64)}]=x;}}')
    if hi:
        near=[j for j in hi if j<=i+12]
        b.append(f'if(x&{1<<random.randrange(12,20)})x=f{random.choice(near)}(x,m);')
        if random.random()<.5: b.append(f'x+=tab[{g}+{(random.choice(near))-g}](x,m);')
    o.append(f'u f{i}(u x,u*m){{'+''.join(b)+'return x;}')
o.append('F tab[]={'+','.join(f'f{i}' for i in range(N))+'};')
o.append('''__attribute__((visibility("default"))) u bench(int groups,int loops){static u m[64];for(int i=0;i<64;i++)m[i]=i*0x9E3779B97F4A7C15ull;u x=1;
for(int l=0;l<loops;l++)for(int g=0;g<groups;g++)x=tab[g*64+(x>>40&7)](x,m);return x;}''')
open(sys.argv[1],'w').write('\n'.join(o))
