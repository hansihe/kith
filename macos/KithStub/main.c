// The executable of every generated app bundle (see KithAgent/Bundles.swift):
// loads KithWindow.framework from Kith.app, at the path the agent wrote into
// this bundle's Info.plist, and hands over. The process keeps this bundle's
// identity (bundle id, name, icon), as Chrome's app shims do, while the
// code lives once, in Kith.app.
#include <CoreFoundation/CoreFoundation.h>
#include <dlfcn.h>
#include <limits.h>
#include <stdio.h>

int main(void) {
    CFBundleRef bundle = CFBundleGetMainBundle();
    CFTypeRef path = bundle ? CFBundleGetValueForInfoDictionaryKey(bundle, CFSTR("KithWindow")) : NULL;
    char buf[PATH_MAX];
    if (!path || CFGetTypeID(path) != CFStringGetTypeID() ||
        !CFStringGetFileSystemRepresentation(path, buf, sizeof buf)) {
        fprintf(stderr, "kith: no KithWindow in Info.plist\n");
        return 1;
    }
    void *window = dlopen(buf, RTLD_NOW | RTLD_LOCAL);
    if (!window) {
        // Kith.app moved or is gone: the agent rewrites bundles on start.
        fprintf(stderr, "kith: %s\n", dlerror());
        return 1;
    }
    int (*run)(void) = (int (*)(void))dlsym(window, "kith_window_main");
    if (!run) {
        fprintf(stderr, "kith: %s\n", dlerror());
        return 1;
    }
    return run();
}
