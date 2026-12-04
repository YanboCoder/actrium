package io.actrium.app.core

import androidx.test.ext.junit.runners.AndroidJUnit4
import io.actrium.actr.realmKeyGenerateSeed
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith

@RunWith(AndroidJUnit4::class)
class ActrNativeLibraryInstrumentedTest {
    @Test
    fun packagedLibraryPassesUniFfiInitialization() {
        // The first SDK call loads libactr from the app and checks UniFFI's ABI.
        assertEquals(32, realmKeyGenerateSeed().size)
    }
}
