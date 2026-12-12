@file:OptIn(ExperimentalMaterial3ExpressiveApi::class, ExperimentalMaterial3Api::class)

package se.synthe.onde

import androidx.annotation.StringRes
import androidx.compose.animation.AnimatedContent
import android.content.res.Configuration
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.animation.animateContentSize
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.RepeatMode
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ButtonGroupDefaults
import androidx.compose.material3.ContainedLoadingIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.FilledTonalIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.LinearWavyProgressIndicator
import androidx.compose.material3.LoadingIndicator
import androidx.compose.material3.MaterialShapes
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.ToggleButton
import androidx.compose.material3.toShape
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import kotlin.math.roundToInt

@Composable
fun OndeScreen(receivers: List<Receiver>, onPlay: (Receiver) -> Unit, onStop: () -> Unit) {
    val status by Streaming.status.collectAsState()
    var settings by rememberSaveable { mutableStateOf(false) }
    val active = (status as? Status.Playing)?.receiver ?: (status as? Status.Connecting)?.receiver
    val onRetry = { (status as? Status.Failed)?.let { onPlay(it.receiver) } ?: Unit }
    val tv = isTelevision()
    // On a TV, the remote starts on the first speaker, or on Stop while playing.
    val first = remember { FocusRequester() }
    LaunchedEffect(tv, receivers.isNotEmpty(), status::class) {
        // Nothing to focus yet (no speaker found) is fine: the next change tries again.
        if (tv) {
            try {
                first.requestFocus()
            } catch (_: IllegalStateException) {
            }
        }
    }
    val speakers: LazyListScope.() -> Unit = {
        item { SectionTitle(if (active == null) R.string.idle_title else R.string.switch_to) }
        if (receivers.isEmpty()) {
            item { Looking() }
        }
        itemsIndexed(receivers, key = { _, r -> r.name }) { i, r ->
            ReceiverRow(
                receiver = r,
                active = r == active,
                shape = segment(i, receivers.size),
                enabled = status !is Status.Connecting,
                modifier = if (i == 0 && status !is Status.Playing) Modifier.focusRequester(first) else Modifier,
            ) { onPlay(r) }
        }
    }
    Scaffold(containerColor = MaterialTheme.colorScheme.surfaceContainerLowest) { padding ->
        BoxWithConstraints(Modifier.fillMaxSize().padding(padding)) {
            if (maxWidth >= 720.dp) {
                // TVs and tablets: what is happening on the left, the speakers on the right.
                Row(
                    Modifier.fillMaxSize().padding(horizontal = 48.dp, vertical = 27.dp),
                    horizontalArrangement = Arrangement.spacedBy(40.dp),
                ) {
                    Column(Modifier.weight(0.46f).verticalScroll(rememberScrollState())) {
                        TopBar(onSettings = { settings = true })
                        Spacer(Modifier.height(20.dp))
                        Stage(status, onStop, onRetry, compact = true, stopFocus = first)
                    }
                    LazyColumn(
                        Modifier.weight(0.54f).fillMaxHeight(),
                        contentPadding = PaddingValues(vertical = 8.dp),
                        verticalArrangement = Arrangement.spacedBy(2.dp),
                        content = speakers,
                    )
                }
            } else {
                LazyColumn(
                    modifier = Modifier.fillMaxSize(),
                    contentPadding = PaddingValues(start = 20.dp, end = 20.dp, top = 16.dp, bottom = 24.dp),
                    verticalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    item { TopBar(onSettings = { settings = true }) }
                    item {
                        Spacer(Modifier.height(24.dp))
                        Stage(status, onStop, onRetry, compact = false, stopFocus = first)
                        Spacer(Modifier.height(28.dp))
                    }
                    speakers()
                }
            }
        }
    }
    if (settings) {
        ModalBottomSheet(onDismissRequest = { settings = false }) { Settings() }
    }
}

@Composable
private fun isTelevision(): Boolean =
    LocalConfiguration.current.uiMode and Configuration.UI_MODE_TYPE_MASK == Configuration.UI_MODE_TYPE_TELEVISION

/** What the remote is on: a ring and a slight lift, as TV launchers do. */
@Composable
private fun Modifier.focusRing(shape: Shape): Modifier {
    var focused by remember { mutableStateOf(false) }
    val scale by animateFloatAsState(if (focused) 1.03f else 1f, MaterialTheme.motionScheme.fastSpatialSpec(), label = "focus")
    val ring = if (focused) MaterialTheme.colorScheme.primary else Color.Transparent
    return onFocusChanged { focused = it.hasFocus }
        .graphicsLayer { scaleX = scale; scaleY = scale }
        .border(3.dp, ring, shape)
}

@Composable
private fun TopBar(onSettings: () -> Unit) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Mascot(Modifier.size(48.dp))
        Spacer(Modifier.size(14.dp))
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.app_name), style = MaterialTheme.typography.headlineMediumEmphasized)
            Text(
                stringResource(R.string.tagline),
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        FilledTonalIconButton(onClick = onSettings, shapes = IconButtonDefaults.shapes(), modifier = Modifier.focusRing(CircleShape)) {
            Icon(painterResource(R.drawable.ic_settings), stringResource(R.string.settings))
        }
    }
}

/** The mascot in its cookie, breathing while it plays. */
@Composable
private fun Mascot(modifier: Modifier, playing: Boolean = false) {
    val scale = if (playing) {
        val pulse = rememberInfiniteTransition(label = "pulse")
        pulse.animateFloat(
            initialValue = 1f,
            targetValue = 1.08f,
            animationSpec = infiniteRepeatable(tween(700, easing = LinearEasing), RepeatMode.Reverse),
            label = "scale",
        ).value
    } else {
        1f
    }
    Box(
        modifier
            .graphicsLayer { scaleX = scale; scaleY = scale }
            .clip(MaterialShapes.Cookie9Sided.toShape())
            .background(Brand.Petrol),
        contentAlignment = Alignment.Center,
    ) {
        // The foreground is drawn on 108 for a 66 safe zone: scale it to fill the cookie.
        Image(painterResource(R.drawable.ic_launcher_foreground), null, Modifier.fillMaxSize().graphicsLayer { scaleX = 1.45f; scaleY = 1.45f })
    }
}

/** What is happening: the first-use note, the speaker playing, or what went wrong. */
@Composable
private fun Stage(status: Status, onStop: () -> Unit, onRetry: () -> Unit, compact: Boolean, stopFocus: FocusRequester) {
    val context = LocalContext.current
    val onboarded by Streaming.onboarded.collectAsState()
    AnimatedContent(status, label = "stage", contentKey = { it::class }) { s ->
        when (s) {
            // Wide screens keep a column for this: the mascot waits there.
            Status.Idle if onboarded && compact -> Box(Modifier.fillMaxWidth().padding(top = 48.dp), Alignment.Center) {
                Mascot(Modifier.size(200.dp))
            }
            Status.Idle -> AnimatedVisibility(!onboarded) {
                Card {
                    Text(stringResource(R.string.idle_body), style = MaterialTheme.typography.bodyLarge)
                    Text(
                        stringResource(R.string.capture_note),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    TextButton(onClick = { Streaming.setOnboarded(context) }, modifier = Modifier.align(Alignment.End)) {
                        Text(stringResource(R.string.got_it))
                    }
                }
            }
            is Status.Connecting -> Card {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    ContainedLoadingIndicator(Modifier.size(56.dp))
                    Spacer(Modifier.size(16.dp))
                    Text(stringResource(R.string.connecting, s.receiver.name), style = MaterialTheme.typography.titleLarge)
                }
            }
            is Status.Playing -> NowPlaying(s.receiver, onStop, compact, stopFocus)
            is Status.Failed -> Card {
                Text(
                    stringResource(R.string.failed, s.message),
                    style = MaterialTheme.typography.titleMedium,
                    color = MaterialTheme.colorScheme.error,
                )
                FilledTonalButton(onClick = onRetry, shapes = ButtonDefaults.shapes()) {
                    Text(stringResource(R.string.retry))
                }
            }
        }
    }
}

@Composable
private fun Card(content: @Composable androidx.compose.foundation.layout.ColumnScope.() -> Unit) {
    Surface(
        shape = RoundedCornerShape(32.dp),
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        modifier = Modifier.fillMaxWidth().animateContentSize(MaterialTheme.motionScheme.defaultSpatialSpec()),
    ) {
        Column(Modifier.padding(24.dp), verticalArrangement = Arrangement.spacedBy(12.dp), content = content)
    }
}

@Composable
private fun NowPlaying(receiver: Receiver, onStop: () -> Unit, compact: Boolean, stopFocus: FocusRequester) {
    val colors = MaterialTheme.colorScheme
    Surface(shape = RoundedCornerShape(40.dp), color = colors.primaryContainer, modifier = Modifier.fillMaxWidth()) {
        Column(
            Modifier.padding(28.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Mascot(Modifier.size(if (compact) 88.dp else 132.dp), playing = true)
            Text(stringResource(R.string.playing_on), style = MaterialTheme.typography.labelLarge, color = colors.onPrimaryContainer)
            Text(receiver.name, style = MaterialTheme.typography.displaySmallEmphasized, color = colors.onPrimaryContainer)
            LinearWavyProgressIndicator(Modifier.fillMaxWidth().height(14.dp))
            Streaming.notice.collectAsState().value?.let {
                Text(it, style = MaterialTheme.typography.bodyMedium, color = colors.error)
            }
            Volume()
            Button(
                onClick = onStop,
                shapes = ButtonDefaults.shapes(),
                modifier = Modifier.fillMaxWidth().height(56.dp).focusRequester(stopFocus).focusRing(CircleShape),
            ) {
                Icon(painterResource(R.drawable.ic_stop), null)
                Spacer(Modifier.size(8.dp))
                Text(stringResource(R.string.stop), style = MaterialTheme.typography.titleMedium)
            }
        }
    }
}

@Composable
private fun Volume() {
    val volume by Streaming.volume.collectAsState()
    // Continuous to the eye, rounded to the volume keys' steps.
    val state = remember { SliderState(volume.toFloat(), 0, 0f..Streaming.STEPS.toFloat()) }
    // The volume keys move it too.
    LaunchedEffect(volume) { if (state.value.roundToInt() != volume) state.value = volume.toFloat() }
    Row(verticalAlignment = Alignment.CenterVertically) {
        Icon(painterResource(R.drawable.ic_volume), stringResource(R.string.volume), tint = MaterialTheme.colorScheme.onPrimaryContainer)
        Spacer(Modifier.size(12.dp))
        Slider(
            state = state,
            onValueChange = { state.value = it; Streaming.setVolume(it.roundToInt()) },
            modifier = Modifier.weight(1f),
        )
    }
}

@Composable
private fun SectionTitle(@StringRes text: Int) {
    Text(
        stringResource(text),
        style = MaterialTheme.typography.titleMediumEmphasized,
        color = MaterialTheme.colorScheme.primary,
        modifier = Modifier.padding(start = 8.dp, bottom = 10.dp),
    )
}

@Composable
private fun Looking() {
    Surface(shape = RoundedCornerShape(24.dp), color = MaterialTheme.colorScheme.surfaceContainer, modifier = Modifier.fillMaxWidth()) {
        Row(Modifier.padding(20.dp), verticalAlignment = Alignment.CenterVertically) {
            LoadingIndicator(Modifier.size(40.dp))
            Spacer(Modifier.size(12.dp))
            Text(stringResource(R.string.looking), style = MaterialTheme.typography.bodyLarge)
        }
    }
}

/** Grouped list corners: round at the ends of the group, tight between rows. */
private fun segment(index: Int, count: Int): Shape {
    val big = 24.dp
    val small = 6.dp
    return RoundedCornerShape(
        topStart = if (index == 0) big else small,
        topEnd = if (index == 0) big else small,
        bottomStart = if (index == count - 1) big else small,
        bottomEnd = if (index == count - 1) big else small,
    )
}

/** Each kind of receiver has its shape. */
private fun badge(r: Receiver) = when {
    r.ours -> MaterialShapes.Cookie7Sided
    r.model?.startsWith("Mac") == true -> MaterialShapes.Square
    r.model?.startsWith("AppleTV") == true -> MaterialShapes.Slanted
    r.model?.startsWith("AudioAccessory") == true -> MaterialShapes.Puffy
    else -> MaterialShapes.Sunny
}

@StringRes
private fun kind(r: Receiver): Int = when {
    r.ours -> R.string.kind_audiopi
    r.model?.startsWith("Mac") == true -> R.string.kind_mac
    r.model?.startsWith("AppleTV") == true -> R.string.kind_appletv
    r.model?.startsWith("AudioAccessory") == true -> R.string.kind_homepod
    else -> R.string.kind_airplay
}

@Composable
private fun ReceiverRow(
    receiver: Receiver,
    active: Boolean,
    shape: Shape,
    enabled: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(
        shape = shape,
        color = if (active) colors.secondaryContainer else colors.surfaceContainer,
        modifier = modifier.fillMaxWidth().focusRing(shape).clip(shape).clickable(enabled = enabled && !active, onClick = onClick),
    ) {
        Row(Modifier.padding(horizontal = 16.dp, vertical = 14.dp), verticalAlignment = Alignment.CenterVertically) {
            Box(
                Modifier
                    .size(48.dp)
                    .clip(badge(receiver).toShape())
                    .background(if (active) colors.secondary else colors.primaryContainer),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    painterResource(R.drawable.ic_speaker),
                    null,
                    tint = if (active) colors.onSecondary else colors.onPrimaryContainer,
                    modifier = Modifier.size(24.dp),
                )
            }
            Spacer(Modifier.size(16.dp))
            Column(Modifier.weight(1f)) {
                Text(receiver.name, style = MaterialTheme.typography.titleMedium, fontWeight = if (active) FontWeight.Bold else null)
                Text(stringResource(kind(receiver)), style = MaterialTheme.typography.bodySmall, color = colors.onSurfaceVariant)
            }
        }
    }
}

/** The sheet behind the settings button: the delay, and a word about the engine. */
@Composable
private fun Settings() {
    val context = LocalContext.current
    val latency by Streaming.latency.collectAsState()
    Column(
        Modifier.padding(horizontal = 24.dp).padding(bottom = 24.dp).navigationBarsPadding(),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        Text(stringResource(R.string.settings), style = MaterialTheme.typography.headlineSmallEmphasized)
        Text(stringResource(R.string.latency), style = MaterialTheme.typography.titleMediumEmphasized, color = MaterialTheme.colorScheme.primary)
        Row(horizontalArrangement = Arrangement.spacedBy(2.dp), modifier = Modifier.fillMaxWidth()) {
            val choices = Streaming.LATENCIES
            choices.forEachIndexed { i, ms ->
                ToggleButton(
                    checked = ms == latency,
                    onCheckedChange = { Streaming.setLatency(context, ms) },
                    shapes = when (i) {
                        0 -> ButtonGroupDefaults.connectedLeadingButtonShapes()
                        choices.lastIndex -> ButtonGroupDefaults.connectedTrailingButtonShapes()
                        else -> ButtonGroupDefaults.connectedMiddleButtonShapes()
                    },
                    modifier = Modifier.weight(1f).semantics { role = Role.RadioButton },
                ) {
                    Text(if (ms < 1000) "0.${ms / 100} s" else "${ms / 1000} s")
                }
            }
        }
        Text(stringResource(R.string.latency_hint), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.height(8.dp))
        Text(stringResource(R.string.about), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}
