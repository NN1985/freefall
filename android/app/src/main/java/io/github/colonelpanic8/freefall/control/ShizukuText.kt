package io.github.colonelpanic8.freefall.control

import android.app.UiAutomation
import android.os.Bundle
import android.view.accessibility.AccessibilityNodeInfo
import androidx.annotation.RequiresApi
import io.github.colonelpanic8.freefall.control.ShizukuPrimitives.Failure

@RequiresApi(30)
internal fun UiAutomation.editFocusedText(
    displayId: Int,
    text: String,
    clear: Boolean,
    checkOpen: () -> Unit = {},
) {
    val window =
        windowsOnAllDisplays[displayId]?.firstOrNull { it.isFocused }
            ?: throw Failure("no focused window on the requested display")
    val field =
        window.root?.findFocus(AccessibilityNodeInfo.FOCUS_INPUT)
            ?: throw Failure("no text field is focused", recoverable = false)
    val problem =
        when {
            !field.refresh() -> "the focused field is no longer on screen"
            field.windowId != window.id -> "the focused field is in another window"
            !field.isFocused -> "the text field lost focus"
            !field.isEditable -> "the focused item is not an editable text field"
            !field.isEnabled -> "the focused text field is disabled"
            else -> null
        }
    if (problem != null) throw Failure(problem, recoverable = false)
    val target =
        FocusedTextField(
            displayId = window.displayId,
            text = if (clear || field.isPassword) null else field.text,
            showingHint = field.isShowingHintText,
            password = field.isPassword,
            start = field.textSelectionStart,
            end = field.textSelectionEnd,
        )
    target.edit(
        displayId,
        text,
        clear,
        setText = { value ->
            checkOpen()
            val arguments = Bundle().apply { putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, value) }
            field.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, arguments)
        },
        setCursor = { offset ->
            checkOpen()
            val arguments =
                Bundle().apply {
                    putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, offset)
                    putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, offset)
                }
            field.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, arguments)
        },
    )
}

@RequiresApi(30)
internal class FocusedTextField(
    private val displayId: Int,
    private val text: CharSequence?,
    private val start: Int,
    private val end: Int,
    private val password: Boolean = false,
    private val showingHint: Boolean = false,
) {
    fun edit(
        requestedDisplay: Int,
        input: String,
        clear: Boolean,
        setText: (String) -> Boolean,
        setCursor: (Int) -> Boolean,
    ) {
        if (displayId != requestedDisplay) throw Failure("the focused field is on another display", recoverable = false)
        if (!clear && password) throw Failure("cannot safely insert into a password field", recoverable = false)

        val existing = if (clear || showingHint) "" else text?.toString()
        if (existing == null && (start != 0 || end != 0)) {
            throw Failure("the field did not expose its text", recoverable = false)
        }
        val value = existing.orEmpty()
        val replaceAll = clear || (value.isEmpty() && start == -1 && end == -1)
        val from = if (replaceAll) 0 else minOf(start, end)
        val to = if (replaceAll) value.length else maxOf(start, end)
        if (!value.validOffset(from) || !value.validOffset(to)) {
            throw Failure("the field did not report a valid selection", recoverable = false)
        }
        val updated = value.replaceRange(from, to, input)
        // ACTION_SET_TEXT moves the cursor to the end. A suffix needs a second action.
        if (!dispatch { setText(updated) }) {
            throw Failure("the field did not confirm the text edit", dispatched = true, recoverable = false)
        }
        if (to < value.length && !dispatch { setCursor(from + input.length) }) {
            throw Failure("text was set but the cursor could not be restored", dispatched = true, recoverable = false)
        }
    }

    private fun String.validOffset(offset: Int): Boolean =
        offset in 0..length &&
            !(offset in 1 until length && this[offset - 1].isHighSurrogate() && this[offset].isLowSurrogate())

    private inline fun dispatch(action: () -> Boolean): Boolean =
        try {
            action()
        } catch (_: Exception) {
            throw Failure("the text edit may have been applied", dispatched = true)
        }
}
