# JNA and the generated bindings are reached by reflection.
-keep class com.sun.jna.** { *; }
-keep class * implements com.sun.jna.** { *; }
-keep class dev.iii.sdk.ffi.** { *; }
-dontwarn java.awt.**
