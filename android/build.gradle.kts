plugins {
    // 对齐本机缓存：Gradle 8.4 + AGP 8.2.2 + Kotlin 1.9.22（daemon JDK 由用户级 gradle.properties 锁 21）
    id("com.android.application") version "8.2.2" apply false
    id("org.jetbrains.kotlin.android") version "1.9.22" apply false
}
