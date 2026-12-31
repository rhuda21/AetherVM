"""Where things are: the work folder, and the parts of the Android SDK."""
import os,sys,glob
HERE=os.path.dirname(os.path.abspath(__file__)).replace('\\','/')
WORK=os.path.abspath(os.environ.get('TETO_WORK',HERE+'/../target/teto')).replace('\\','/')
def newest(pattern):
    found=sorted(glob.glob(pattern),key=lambda p:[int(x) if x.isdigit() else 0 for x in p.replace('\\','/').split('/')[-1].split('.')])
    if not found: sys.exit(f'Not found: {pattern}\nSet ANDROID_HOME to the Android SDK folder. It needs the NDK and CMake.')
    return found[-1].replace('\\','/')
SDK=(os.environ.get('ANDROID_HOME') or os.environ.get('ANDROID_SDK_ROOT') or os.environ.get('LOCALAPPDATA','')+'/Android/Sdk').replace('\\','/')
NDK_ROOT=newest(SDK+'/ndk/*')
NDK=NDK_ROOT+'/toolchains/llvm/prebuilt/windows-x86_64'
NINJA=newest(SDK+'/cmake/*')+'/bin/ninja.exe'
ADB=SDK+'/platform-tools/adb.exe'
