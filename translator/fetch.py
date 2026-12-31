"""Gets Teto and the few pieces of Android it needs, about 10 MB, and applies teto.patch.
What is already there is not downloaded again."""
import os,shutil,subprocess,tarfile,urllib.request
from paths import HERE,WORK
TETO,COMMIT='https://github.com/denialwm/teto.git','18e25b04619a'
ANDROID,TAG='https://android.googlesource.com/platform','refs/tags/android-17.0.0_r2'
PIECES={'libbase':'system/libbase','libziparchive':'system/libziparchive','libprocinfo':'system/libprocinfo','liblog':'system/logging:liblog/include',
 'nativebridge':'art:libnativebridge','nbs':'frameworks/libs/native_bridge_support','cutils':'system/core:libcutils/include','fmt':'external/fmtlib',
 'zlib':'external/zlib','bionic_private':'bionic:libc/private','bionic_platform':'bionic:libc/platform'}
def git(*a): subprocess.run(['git',*a],check=True)
def main():
    os.makedirs(WORK+'/dl',exist_ok=True); src=WORK+'/src'
    if not os.path.exists(src):
        git('-c','core.autocrlf=false','clone',TETO,src); git('-C',src,'checkout','-q',COMMIT)
        git('-C',src,'apply','--whitespace=nowarn',HERE+'/teto.patch')
    for name,where in PIECES.items():
        archive,to=f'{WORK}/dl/{name}.tgz',f'{WORK}/ext/{name}'
        if not os.path.exists(archive):
            repo,_,sub=where.partition(':'); print('Getting',name,flush=True)
            urllib.request.urlretrieve(f"{ANDROID}/{repo}/+archive/{TAG}{'/'+sub if sub else ''}.tar.gz",archive+'.part'); os.replace(archive+'.part',archive)
        if not os.path.exists(to):
            with tarfile.open(archive) as t:  # Windows has no use for the links in there
                t.extractall(to+'.part',members=[m for m in t if m.isfile() or m.isdir()],filter='data')
            os.replace(to+'.part',to)
    # Headers that Android's build finds in other places
    compat=WORK+'/ext/compat'
    shutil.copytree(WORK+'/ext/bionic_private',compat+'/private',dirs_exist_ok=True)
    shutil.copytree(WORK+'/ext/bionic_platform/bionic',compat+'/platform/bionic',dirs_exist_ok=True)
    os.makedirs(compat+'/gtest',exist_ok=True)
    open(compat+'/gtest/gtest_prod.h','w').write('#define FRIEND_TEST(a, b) friend class a##_##b##_Test\n')
    print('Ready in',WORK)
main()
