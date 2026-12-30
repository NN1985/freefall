package io.github.colonelpanic8.freefall.wear

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.wear.compose.foundation.requestFocusOnHierarchyActive
import androidx.wear.compose.foundation.rotary.RotaryScrollableDefaults
import androidx.wear.compose.foundation.rotary.rotaryScrollable
import androidx.wear.compose.material3.MaterialTheme
import androidx.wear.compose.material3.Text
import kotlinx.coroutines.delay

/** Shows the screen Skydive is using. The conversation continues underneath. */
class ScreenActivity : ComponentActivity() {
    private val client get() = (application as WatchApplication).client

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            val state by client.state.collectAsStateWithLifecycle()
            LaunchedEffect(state.session.hasScreen) { if (!state.session.hasScreen) finish() }
            KeepAwake(state)
            MaterialTheme(colorScheme = Colors) { PhoneScreen(client) }
        }
    }

    override fun onStart() {
        super.onStart()
        client.activityStarted()
    }

    override fun onStop() {
        client.activityStopped()
        super.onStop()
    }
}

/** Fills the width so text stays legible. Tapping switches to the whole screen at once. */
@Composable
private fun PhoneScreen(client: PhoneClient) {
    val frame by client.frame.collectAsStateWithLifecycle()
    var whole by remember { mutableStateOf(false) }
    val scroll = rememberScrollState()
    val focus = remember { FocusRequester() }
    LaunchedEffect(client) {
        while (true) {
            client.refreshFrame()
            delay(300)
        }
    }
    Box(
        modifier = Modifier.fillMaxSize().background(Color.Black).clickable { whole = !whole },
        contentAlignment = Alignment.Center,
    ) {
        val image = frame
        if (image == null) {
            Text("Loading screen…", style = MaterialTheme.typography.labelMedium)
        } else if (whole) {
            Image(image.asImageBitmap(), "Phone screen", Modifier.fillMaxSize(), contentScale = ContentScale.Fit)
        } else {
            Image(
                image.asImageBitmap(),
                "Phone screen",
                Modifier
                    .fillMaxWidth()
                    .requestFocusOnHierarchyActive()
                    .rotaryScrollable(
                        RotaryScrollableDefaults.behavior(scroll),
                        focus,
                    ).verticalScroll(scroll)
                    .padding(vertical = 40.dp),
                contentScale = ContentScale.FillWidth,
            )
        }
    }
}
