// Stands in for Android's log library in the helper program that runs during the build.
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <string>
#include <string_view>
#include <vector>
extern "C" int __android_log_print(int, const char*, const char* f, ...) { va_list a; va_start(a, f); int n = vfprintf(stderr, f, a); va_end(a); return n; }
extern "C" [[noreturn]] void __android_log_assert(const char* c, const char*, const char* f, ...) { fprintf(stderr, "%s: ", c ? c : ""); if (f) { va_list a; va_start(a, f); vfprintf(stderr, f, a); va_end(a); } abort(); }
namespace android::base {
std::vector<std::string> Split(const std::string& s, const std::string&) { return {s}; }
std::string Dirname(std::string_view s) { return std::string(s); }
}
