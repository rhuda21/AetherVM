"""Builds Teto's main library without Android's build system: reads its Android.bp files, runs the
code generators, and lets ninja compile the rest with the NDK.
Run fetch.py first. `build.py` makes the library, `build.py tests` the test program."""
import sys,os,subprocess,json,pathlib
from bp import *
from paths import HERE,WORK,NDK_ROOT,NDK,NINJA
TESTS='tests' in sys.argv[1:]
SRC='src'; OUT='out-tests' if TESTS else 'out'
os.chdir(WORK)
CXX=NDK+'/bin/clang++.exe'; TARGET='x86_64-linux-android36'
M=load(SRC)
for m in M.values(): m['_root']=SRC
X=load('ext/nbs')
for n,m in X.items():
    if n not in M: m['_root']='ext/nbs'; M[n]=m
EXT={'libbase':['ext/libbase/include','ext/fmt/include'],'libbase_headers':['ext/libbase/include','ext/fmt/include'],'liblog':['ext/liblog'],'liblog_headers':['ext/liblog'],
 'libziparchive':['ext/libziparchive/include','ext/libziparchive/incfs_support/include'],'libz':['ext/zlib'],'libprocinfo':['ext/libprocinfo/include'],'jni_headers':['ext/nativebridge/include/nativebridge','ext/nativebridge/include']}
def name(n): return n.split(':')[-1]
F={}
def fl(n):
    n=name(n)
    if n not in M: return None
    if n not in F: F[n]=flat(M,n); F[n]['_root']=M[n]['_root']
    return F[n]
def base(f): return os.path.normpath(os.path.join(f['_root'],f['_dir'])).replace('\\','/')
def gendir(f): return f"{OUT}/gen/{f['name']}"
def srcs(f):
    o=[]
    for s in f.get('srcs',[]):
        if s.startswith(':'):
            g=fl(s[1:]); 
            if g is None: raise SystemExit('missing '+s)
            if g['_kind']=='filegroup': o+=srcs(g)
            else: gen(g['name']); o+=[f"{gendir(g)}/{x}" for x in g['out']]
        elif '*' in s: o+=sorted(p.as_posix() for p in pathlib.Path(base(f)).glob(s))
        else: o.append(f"{base(f)}/{s}")
    return o
done=set()
def pydirs(n,seen):
    f=fl(n)
    if f is None or n in seen: return []
    seen.add(n); o=[os.path.dirname(s) for s in srcs(f)]
    for l in f.get('libs',[]): o+=pydirs(l,seen)
    return o
def gen(n):
    f=fl(n)
    if n in done: return
    done.add(n); d=gendir(f); outs=[f"{d}/{x}" for x in f['out']]; ins=srcs(f)
    tool=f['tools'][0]; t=fl(tool); 
    if t['_kind'].startswith('python'): cmd=[sys.executable,f"{base(t)}/{t['main']}"]; dep=[cmd[1]]
    else: cmd=hosttool(tool); dep=[f'{OUT}/{tool}']
    if all(os.path.exists(o) for o in outs) and min(map(os.path.getmtime,outs))>=max([os.path.getmtime(i) for i in ins+dep]): return
    for o in outs: os.makedirs(os.path.dirname(o),exist_ok=True)
    for w in f['cmd'].replace(f'$(location {tool})','').split():
        cmd+= outs if w=='$(out)' else ins if w=='$(in)' else [w]
    env=dict(os.environ,PYTHONUTF8='1',PYTHONPATH=os.pathsep.join(os.path.abspath(p) for p in pydirs(tool,set())) if t['_kind'].startswith('python') else '')
    r=subprocess.run(cmd,env=env,capture_output=True,text=True)
    if r.returncode: raise SystemExit(f"{n}: {' '.join(cmd)[:600]}\n{r.stdout[-1500:]}{r.stderr[-2500:]}")
def hosttool(tool):
    exe=f'{OUT}/{tool}'
    f=fl(tool); t=flat(M,tool)
    # its own parts are under target.linux
    def lin(n):
        m=M[n]; o=dict(json.loads(json.dumps(m.get('target',{}).get('linux',{}))))
        for d in m.get('defaults',[]):
            if d in M: merge(o,lin(d))
        return o
    x=merge(json.loads(json.dumps(f)),lin(tool)); F[tool]=x
    todo=[('',x)]+[(l,fl(l)) for l in x.get('static_libs',[])]
    objs=[]
    if not os.path.exists(exe):
        from concurrent.futures import ThreadPoolExecutor
        def one(j):
            mod,s,i=j; o=f"{OUT}/host/{mod['name']}/{os.path.basename(s)}.o"; os.makedirs(os.path.dirname(o),exist_ok=True)
            if not os.path.exists(o):
                r=subprocess.run([CXX,f'--target={TARGET}','-O0',*FLAGS,*mod.get('cflags',[]),'-w',*i,'-c',s,'-o',o],capture_output=True,text=True)
                if r.returncode: return (None,s+r.stderr[:4000])
            return (o,'')
        jobs=[(m,s,incs(m)) for n,m in todo for s in srcs(m)]+[({'name':'log'},HERE+'/host_log.cc',[])]
        for o,e in ThreadPoolExecutor(6).map(one,jobs):
            if not o: raise SystemExit(f'{tool}: {e}')
            objs.append(o)
        r=subprocess.run([CXX,f'--target={TARGET}','-static','-o',exe,*objs],capture_output=True,text=True)
        if r.returncode: raise SystemExit(f'{tool} link\n'+r.stderr[:4000])
    p=os.path.abspath(exe).replace('\\','/'); return ['wsl.exe','-e','/mnt/'+p[0].lower()+p[2:]]
FLAGS=['-std=gnu++20','-fno-exceptions','-fno-rtti','-fPIC','-ffunction-sections','-fdata-sections','-fno-strict-aliasing','-DANDROID','-D_FILE_OFFSET_BITS=64']
def exports(n,seen=None):
    seen=set() if seen is None else seen; n=name(n)
    if n in seen: return []
    seen.add(n)
    if n in EXT: return list(EXT[n])
    f=fl(n)
    if f is None: return []
    o=[f"{base(f)}/{d}" for d in f.get('export_include_dirs',[])]
    for g in f.get('export_generated_headers',[]): o+=genincs(g)
    for d in f.get('export_header_lib_headers',[])+f.get('export_static_lib_headers',[]): o+=exports(d,seen)
    return o
def genincs(g):
    gen(name(g)); f=fl(g); d=gendir(f); return [d]+[f'{d}/{e}' for e in f.get('export_include_dirs',[])]
def incs(f):
    o=[base(f)]+[f"{base(f)}/{d}" for d in f.get('local_include_dirs',[])+f.get('export_include_dirs',[])]
    for g in f.get('generated_headers',[])+f.get('export_generated_headers',[]): o+=genincs(g)
    for k in('header_libs','static_libs','whole_static_libs','shared_libs'):
        for d in f.get(k,[]): o+=exports(d)
    u=[]; [u.append(i) for i in o if i not in u]
    return ['-I'+i for i in u]+['-isystem'+i for i in SYS]
SYS=['ext/libbase/include','ext/fmt/include','ext/liblog','ext/libziparchive/include','ext/libprocinfo/include','ext/nativebridge/include','ext/nativebridge/include/nativebridge','ext/cutils','ext/compat','ext/compat/platform']
def ext(nm,files,inc,extra=()): return {'name':nm,'_ext':files,'_inc':['-I'+i for i in inc]+['-isystem'+i for i in SYS],'cflags':list(extra)}
def glob(d,names): return [f'{d}/{n}' for n in names.split()]
GT=NDK_ROOT+'/sources/third_party/googletest'
if TESTS: SYS.insert(0,GT+'/include')
EXTMOD={
 'libbase':ext('libbase',glob('ext/libbase','chrono_utils.cpp cmsg.cpp file.cpp hex.cpp logging.cpp mapped_file.cpp parsebool.cpp parsenetaddress.cpp posix_strerror_r.cpp process.cpp properties.cpp result.cpp stringprintf.cpp strings.cpp threads.cpp errors_unix.cpp')+['ext/fmt/src/format.cc'],['ext/libbase','ext/libbase/include','ext/fmt/include'],['-std=gnu++23']),
 'libziparchive':ext('libziparchive',glob('ext/libziparchive','zip_archive.cc zip_archive_stream_entry.cc zip_cd_entry_map.cc zip_error.cpp zip_writer.cc incfs_support/signal_handling.cpp'),['ext/libziparchive','ext/libziparchive/include','ext/libziparchive/incfs_support/include'],['-DZLIB_CONST','-DZIPARCHIVE_DISABLE_CALLBACK_API=0','-DINCFS_SUPPORT_DISABLED=1']),
 'gtest':ext('gtest',[GT+'/src/gtest-all.cc'],[GT,GT+'/include']),
 'libprocinfo':ext('libprocinfo',['ext/libprocinfo/process.cpp'],['ext/libprocinfo/include'])}
def main():
    todo=['libberberis_tests_main','libberberis_heavy_optimizer_arm64_unit_tests','libberberis_heavy_optimizer_arm64','libberberis_backend_arm64_to_x86_64','libberberis_code_gen_lib_arm64','libberberis_lite_translator_arm64_to_x86_64','libberberis_runtime','libberberis_runtime_arm64','libberberis_runtime_primitives_arm64','libberberis_guest_os_primitives_arm64','libberberis_guest_state_arm64','libberberis_kernel_api_arm64','libberberis_interpreter_arm64','libberberis_intrinsics_arm64','libberberis_macro_assembler_riscv64_to_x86_64','libberberis_guest_abi_arm64','libberberis_proxy_loader_arm64','libberberis_assembler','libberberis_base','libberberis_elf_backed_exec_region','libberberis_instrument','libberberis_runtime_primitives','libberberis_tinyloader','libbase','gtest'] if TESTS else ['libberberis_arm64']; mods=[]; seen=set()
    while todo:
        n=name(todo.pop(0))
        if n in seen: continue
        seen.add(n)
        if n in EXTMOD: mods.append(EXTMOD[n]); continue
        f=fl(n)
        if f is None: print('left out:',n); continue
        mods.append(f)
        todo+=f.get('whole_static_libs',[])+f.get('static_libs',[])
    esc=lambda s:s.replace('$','$$').replace(':','$:').replace(' ','$ ')
    L=[f'ninja_required_version = 1.10',f'cxx = {CXX}',
     'rule cxx','  command = $cxx --target='+TARGET+' -O2 -flto=thin '+' '.join(FLAGS)+' $flags -w -MD -MF $out.d -c $in -o $out','  depfile = $out.d','  deps = gcc','  description = $in',
     'rule link','  command = $cxx --target='+TARGET+' -shared -O2 -flto=thin -static-libstdc++ -Wl,-soname,libberberis_arm64.so -Wl,-z,max-page-size=16384 -Wl,--no-undefined -Wl,--exclude-libs,libc++_static.a:libc++abi.a:libunwind.a -Wl,--gc-sections -Wl,-Bsymbolic-functions -o $out @$out.rsp -lz -llog -landroid -ldl -lm','  rspfile = $out.rsp','  rspfile_content = $in']
    objs=[]
    for f in mods:
        ss=list(f['_ext']) if '_ext' in f else [s for s in srcs(f) if s.endswith(('.cc','.cpp','.S','.c'))]
        if not ss: continue
        ii=f['_inc'] if '_ext' in f else incs(f)
        if '_ext' not in f:
            for g in f.get('generated_sources',[]): gen(name(g)); ss+=[f"{gendir(fl(g))}/{x}" for x in fl(g)['out'] if x.endswith('.cc')]
        L.append(f"flags_{f['name']} = "+' '.join([c for c in f.get('cflags',[])+f.get('cppflags',[]) if not c.startswith('-W')]+ii))
        for s in ss:
            o=f"{OUT}/obj/{f['name']}/"+s.replace('/','_').replace(':','')+'.o'; objs.append(o)
            L+= [f'build {esc(o)}: cxx {esc(s)}',f"  flags = $flags_{f['name']}"]
    if TESTS:
        L+=['rule exe','  command = $cxx --target='+TARGET+' -O1 -static-libstdc++ -rdynamic -o $out @$out.rsp -lz -llog -landroid -ldl -lm','  rspfile = $out.rsp','  rspfile_content = $in']
        L=[l.replace(' -O2 -flto=thin ',' -O1 ') for l in L]
    stub=f'{OUT}/libdl_android.so'; os.makedirs(OUT,exist_ok=True)
    L+=[f'build {OUT}/'+('tests: exe ' if TESTS else 'libberberis_arm64.so: link ')+' '.join(map(esc,objs))+' '+stub]
    if not os.path.exists(stub):
        subprocess.run([CXX.replace('++',''),f'--target={TARGET}','-shared','-nostdlib','-Wl,-soname,libdl_android.so','-o',stub,HERE+'/dl_stub.c'],check=True)
    open(f'{OUT}/build.ninja','w').write('\n'.join(L)+'\n'); print(len(mods),'modules',len(objs),'files',flush=True)
    if subprocess.run([NINJA,'-f',f'{OUT}/build.ninja','-j','6']).returncode: sys.exit(1)
    made=f'{OUT}/'+('tests' if TESTS else 'libberberis_arm64.so'); small=made+'.stripped'
    subprocess.run([NDK+'/bin/llvm-strip.exe','--strip-unneeded','-o',small,made],check=True); print('Made',f'{WORK}/{small}')
main()
