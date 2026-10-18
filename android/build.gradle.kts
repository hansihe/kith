plugins {
    alias(libs.plugins.android.application) apply false
    // Only puts this KGP version on the classpath; AGP's built-in Kotlin
    // support picks it up.
    alias(libs.plugins.kotlin.android) apply false
}
