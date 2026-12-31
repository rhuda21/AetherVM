// Stands in for Android's libdl_android.so and part of liblog, which the NDK does not have, while
// linking. On Android the real ones are used.
void android_create_namespace() {}
void android_get_exported_namespace() {}
void android_init_anonymous_namespace() {}
void android_link_namespaces() {}
void android_link_namespaces_all_libs() {}
void android_get_LD_LIBRARY_PATH() {}
void android_update_LD_LIBRARY_PATH() {}
void android_set_application_target_sdk_version() {}
void __android_log_error_write() {}
