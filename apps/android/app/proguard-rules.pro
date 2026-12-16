# 保留 Rust JNI 入口单例及全部 native 方法名与描述符
-keep class app.qingjian.inputmethod.core.Native { *; }
-keepclasseswithmembernames,includedescriptorclasses class * {
    native <methods>;
}

# 保留 AndroidManifest.xml 与 res/xml/method.xml settingsActivity 声明的系统入口组件
-keep class app.qingjian.inputmethod.QingjianApp { *; }
-keep class app.qingjian.inputmethod.service.QingjianInputMethodService { *; }
-keep class app.qingjian.inputmethod.settings.home.MainActivity { *; }
-keep public class * extends android.app.Activity
-keep public class * extends android.app.Service
-keep public class * extends android.content.BroadcastReceiver
-keep public class * extends android.content.ContentProvider

# 保留自定义 View 标准构造器与通过字符串还原的枚举常量
-keepclasseswithmembers class * extends android.view.View {
    public <init>(android.content.Context);
    public <init>(android.content.Context, android.util.AttributeSet);
    public <init>(android.content.Context, android.util.AttributeSet, int);
}
-keepclassmembers enum * {
    public static **[] values();
    public static ** valueOf(java.lang.String);
    public static kotlin.enums.EnumEntries getEntries();
}

# 保留崩溃堆栈行号便于线上排障
-keepattributes SourceFile,LineNumberTable
-renamesourcefileattribute SourceFile
