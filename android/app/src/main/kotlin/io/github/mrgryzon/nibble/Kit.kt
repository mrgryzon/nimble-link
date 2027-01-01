// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import androidx.activity.compose.LocalOnBackPressedDispatcherOwner
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/*
 * The building blocks of every page: a page with its top bar, headings, cards of rows and the
 * small tinted icon tiles.
 */

/** A page with a top bar, which content never scrolls under. [back]: the arrow, as "Back". */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun Frame(
    title: String,
    back: Boolean = true,
    actions: @Composable RowScope.() -> Unit = {},
    content: @Composable (Modifier) -> Unit,
) {
    val dispatcher = LocalOnBackPressedDispatcherOwner.current?.onBackPressedDispatcher
    Scaffold(
        topBar = {
            TopAppBar(
                title = { Text(title, maxLines = 1, overflow = TextOverflow.MiddleEllipsis) },
                navigationIcon = {
                    // The same way as the system's "back", with all that it does.
                    if (back) {
                        IconButton({ dispatcher?.onBackPressed() }) {
                            Icon(painterResource(R.drawable.ic_back), stringResource(R.string.back))
                        }
                    }
                },
                actions = actions,
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.background,
                ),
            )
        },
        contentWindowInsets = WindowInsets.safeDrawing,
    ) { inner -> content(Modifier.fillMaxSize().padding(inner).consumeWindowInsets(inner)) }
}

/** A [Frame] whose content scrolls, so that large fonts fit. */
@Composable
internal fun Page(
    title: String,
    back: Boolean = true,
    actions: @Composable RowScope.() -> Unit = {},
    content: @Composable ColumnScope.() -> Unit,
) = Frame(title, back, actions) { modifier ->
    Column(
        modifier.verticalScroll(rememberScrollState()).padding(start = 16.dp, end = 16.dp, bottom = 24.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
        content = content,
    )
}

@Composable
internal fun Page(title: Int, content: @Composable ColumnScope.() -> Unit) =
    Page(stringResource(title), content = content)

/** A paragraph. */
@Composable
internal fun Line(text: String) = Text(text, style = MaterialTheme.typography.bodyLarge)

@Composable
internal fun Line(text: Int) = Line(stringResource(text))

@Composable
internal fun Heading(title: Int) = Text(
    stringResource(title),
    Modifier.padding(start = 4.dp, top = 8.dp).semantics { heading() },
    style = MaterialTheme.typography.titleMedium,
)

/** A card of rows, with a [Divide] between them. */
@Composable
internal fun Group(modifier: Modifier = Modifier, content: @Composable ColumnScope.() -> Unit) = Card(
    modifier.fillMaxWidth(),
    shape = RoundedCornerShape(20.dp),
    colors = CardDefaults.cardColors(
        containerColor = MaterialTheme.colorScheme.surfaceContainerLowest,
        contentColor = MaterialTheme.colorScheme.onSurface,
    ),
    border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
    content = content,
)

@Composable
internal fun Divide() = HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)

internal enum class Tone { ON, OFF, AMBER }

/** An icon in a small rounded square. Decoration, unless it has a [description]. */
@Composable
internal fun Tile(icon: Int, tone: Tone = Tone.ON, size: Dp = 40.dp, description: String? = null) {
    val colors = MaterialTheme.colorScheme
    val (background, foreground) = when (tone) {
        Tone.ON -> colors.primaryContainer to LocalExtra.current.accentText
        Tone.OFF -> colors.surfaceVariant to colors.onSurfaceVariant
        Tone.AMBER -> colors.tertiaryContainer to colors.onTertiaryContainer
    }
    Box(
        Modifier.size(size).background(background, RoundedCornerShape(size * 0.3f)),
        contentAlignment = Alignment.Center,
    ) {
        Icon(painterResource(icon), description, Modifier.size(size * 0.55f), tint = foreground)
    }
}

/** One row: something at the start, the words, something at the end. */
@Composable
internal fun Item(
    modifier: Modifier = Modifier,
    leading: (@Composable () -> Unit)? = null,
    trailing: (@Composable () -> Unit)? = null,
    content: @Composable ColumnScope.() -> Unit,
) {
    Row(
        modifier.fillMaxWidth().heightIn(min = 64.dp).padding(horizontal = 14.dp, vertical = 10.dp),
        horizontalArrangement = Arrangement.spacedBy(14.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        leading?.invoke()
        Column(Modifier.weight(1f), content = content)
        trailing?.invoke()
    }
}

@Composable
internal fun Title(text: String, maxLines: Int = Int.MAX_VALUE) =
    Text(text, maxLines = maxLines, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.titleMedium)

@Composable
internal fun Sub(text: String) = Text(
    text,
    style = MaterialTheme.typography.bodyMedium,
    color = MaterialTheme.colorScheme.onSurfaceVariant,
)

@Composable
private fun Chevron() = Icon(
    painterResource(R.drawable.ic_chevron),
    null,
    Modifier.size(20.dp),
    tint = MaterialTheme.colorScheme.onSurfaceVariant,
)

/** A row that leads somewhere, with what is set there now. */
@Composable
internal fun NavRow(
    icon: Int,
    title: String,
    value: String? = null,
    tone: Tone = Tone.ON,
    enabled: Boolean = true,
    onClick: () -> Unit,
) = Item(
    Modifier.clickable(enabled = enabled, role = Role.Button, onClick = onClick),
    leading = { Tile(icon, if (enabled) tone else Tone.OFF) },
    trailing = { Chevron() },
) {
    Title(title)
    value?.let { Sub(it) }
}

/** The whole row toggles, so that its text is the switch's label. */
@Composable
internal fun SwitchRow(
    title: String,
    on: Boolean,
    enabled: Boolean,
    icon: Int? = null,
    what: String? = null,
    onChange: (Boolean) -> Unit,
) = Item(
    Modifier.toggleable(on, enabled = enabled, role = Role.Switch, onValueChange = onChange),
    leading = icon?.let { { Tile(it, if (on) Tone.ON else Tone.OFF) } },
    trailing = { Switch(checked = on, onCheckedChange = null, enabled = enabled) },
) {
    Title(title)
    what?.let { Sub(it) }
}

@Composable
internal fun ChoiceRow(
    title: String,
    selected: Boolean,
    enabled: Boolean = true,
    what: String? = null,
    onSelect: () -> Unit,
) = Item(
    Modifier.selectable(selected, enabled = enabled, role = Role.RadioButton, onClick = onSelect),
    leading = { RadioButton(selected, onClick = null, enabled = enabled) },
) {
    Title(title)
    what?.let { Sub(it) }
}

/** One choice of a few, under what it is about. */
@Composable
internal fun <T> Choices(
    icon: Int,
    title: String,
    tone: Tone,
    options: List<Pair<T, Int>>,
    selected: T,
    enabled: Boolean,
    onSelect: (T) -> Unit,
) {
    Item(leading = { Tile(icon, tone) }) { Title(title) }
    Column(Modifier.selectableGroup()) {
        options.forEach { (option, label) ->
            ChoiceRow(stringResource(label), option == selected, enabled) { onSelect(option) }
        }
    }
}

/** A row that shows and hides what is below it; [value] sums that up. */
@Composable
internal fun ExpandRow(icon: Int, title: String, value: String?, open: Boolean, onToggle: () -> Unit) {
    val state = stringResource(if (open) R.string.expanded else R.string.collapsed)
    Item(
        Modifier.clickable(role = Role.Button, onClick = onToggle).semantics { stateDescription = state },
        leading = { Tile(icon, Tone.OFF) },
        trailing = {
            Row(verticalAlignment = Alignment.CenterVertically) {
                value?.let { Sub(it) }
                Spacer(Modifier.width(8.dp))
                Icon(
                    painterResource(if (open) R.drawable.ic_collapse else R.drawable.ic_expand),
                    null,
                    Modifier.size(20.dp),
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        },
    ) { Title(title) }
}

/** A dot and the word "Connected" in the success colour, or the other states in grey. */
@Composable
internal fun StatusText(text: String, connected: Boolean) {
    if (!connected) {
        Sub(text)
        return
    }
    val color = LocalExtra.current.success
    Row(verticalAlignment = Alignment.CenterVertically) {
        Canvas(Modifier.padding(end = 6.dp).size(8.dp)) { drawCircle(color) }
        Text(text, style = MaterialTheme.typography.bodyMedium, color = color)
    }
}

/** A text button whose words are readable in the dark too. */
@Composable
internal fun TextAction(
    text: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    danger: Boolean = false,
) = TextButton(
    onClick,
    modifier,
    enabled = enabled,
    colors = ButtonDefaults.textButtonColors(
        contentColor = if (danger) MaterialTheme.colorScheme.error else LocalExtra.current.accentText,
    ),
) { Text(text) }

@Composable
internal fun fieldColors() = OutlinedTextFieldDefaults.colors(
    focusedLabelColor = LocalExtra.current.accentText,
    focusedBorderColor = LocalExtra.current.accentText,
    cursorColor = LocalExtra.current.accentText,
)
