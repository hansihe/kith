package dev.irohdirect.browser

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import android.util.Log
import java.io.File
import java.security.KeyStore
import java.security.SecureRandom
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * The phone's 32-byte master secret: every per-server identity is derived
 * from it, so it *is* the phone's identity towards every paired server.
 *
 * **Losing it means re-pairing with every server** (each needs a new
 * invite), and the servers keep listing the old identity until removed.
 * There is no recovery: it's generated on first run and never leaves the
 * device.
 *
 * Stored as AES-256-GCM ciphertext in app-private storage
 * ([Context.getNoBackupFilesDir]), with the key in the Android Keystore.
 * The Keystore key can't be exported, and doesn't survive a backup and
 * restore either, which is why the ciphertext is excluded from backups.
 * Clearing the app's data or uninstalling deletes both.
 */
class MasterSecret(context: Context) {
    private val file = AtomicFile(File(context.noBackupFilesDir, FILE_NAME))

    /** Returns the secret, creating and storing one on first run. */
    fun loadOrCreate(): ByteArray {
        val keyStore = KeyStore.getInstance(KEYSTORE).apply { load(null) }
        val stored = if (file.baseFile.exists()) file.readFully() else null
        val key = keyStore.getKey(KEY_ALIAS, null) as SecretKey?
        if (stored != null && key != null) {
            // Don't fall back to a new secret if this fails: that would
            // silently replace an identity that may still be readable later.
            return decrypt(key, stored).also { Log.i(TAG, "master secret loaded") }
        }
        if (stored != null) {
            // The key is gone (e.g. the Keystore was reset), so the stored
            // secret can never be read again. Keep it for forensics.
            Log.e(TAG, "MASTER_SECRET_LOST: Keystore key missing; every server must be paired again")
            file.baseFile.renameTo(File(file.baseFile.path + ".unreadable"))
        }
        val secret = ByteArray(SECRET_BYTES).also { SecureRandom().nextBytes(it) }
        write(encrypt(key ?: generateKey(), secret))
        Log.i(TAG, "master secret created")
        return secret
    }

    private fun generateKey(): SecretKey = KeyGenerator
        .getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE)
        .apply {
            init(
                KeyGenParameterSpec.Builder(
                    KEY_ALIAS,
                    KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
                )
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256)
                    .build(),
            )
        }
        .generateKey()

    /** Format: version byte, IV length, IV, ciphertext with GCM tag. */
    private fun encrypt(key: SecretKey, secret: ByteArray): ByteArray {
        val cipher = Cipher.getInstance(TRANSFORMATION).apply { init(Cipher.ENCRYPT_MODE, key) }
        val iv = cipher.iv
        return byteArrayOf(FORMAT_VERSION, iv.size.toByte()) + iv + cipher.doFinal(secret)
    }

    private fun decrypt(key: SecretKey, stored: ByteArray): ByteArray {
        check(stored.size > 2 && stored[0] == FORMAT_VERSION) { "unknown master secret format" }
        val ivEnd = 2 + stored[1]
        val cipher = Cipher.getInstance(TRANSFORMATION).apply {
            init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(TAG_BITS, stored.copyOfRange(2, ivEnd)))
        }
        return cipher.doFinal(stored, ivEnd, stored.size - ivEnd).also {
            check(it.size == SECRET_BYTES) { "master secret has ${it.size} bytes" }
        }
    }

    private fun write(bytes: ByteArray) {
        val out = file.startWrite()
        try {
            out.write(bytes)
            file.finishWrite(out)
        } catch (e: Exception) {
            file.failWrite(out)
            throw e
        }
    }

    private companion object {
        const val KEYSTORE = "AndroidKeyStore"
        const val KEY_ALIAS = "kith-master-secret"
        const val FILE_NAME = "master-secret.bin"
        const val TRANSFORMATION = "AES/GCM/NoPadding"
        const val TAG_BITS = 128
        const val SECRET_BYTES = 32
        const val FORMAT_VERSION: Byte = 1
    }
}
