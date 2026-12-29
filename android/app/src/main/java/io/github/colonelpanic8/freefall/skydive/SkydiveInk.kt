package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.auth.str
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.floatOrNull
import kotlin.math.abs

internal fun JsonObject.displayText(): String? =
    listOf("text", "label", "title", "label_text").firstNotNullOfOrNull { key ->
        str(key)?.takeIf { it.isNotBlank() }
    }

internal fun String?.isSkydiveDrawing() = this in DRAWINGS

// computer.text is keyboard input. Only drawing namespaces may alias it to a label.
private val DRAWINGS =
    setOf("computer.ink", "computer.text1", "computer.label", "computer.annotations.clear", "annotations.clear") +
        listOf("annotation", "annotations", "drawing").flatMap { prefix ->
            listOf("text", "text1", "label", "ink", "clear").map { "$prefix.$it" }
        }

data class InkPoint(
    val x: Float,
    val y: Float,
)

sealed interface SkydiveInk {
    data object Clear : SkydiveInk

    data class Mark(
        val points: List<InkPoint>,
        val size: Float,
        val color: String,
        val label: String? = null,
        val erase: Boolean = false,
    ) : SkydiveInk
}

/** Decode marks in video coordinates, retaining relative positions until the next clear. */
internal class SkydiveInkDecoder(
    private val display: SkydiveDisplay,
) {
    private val positions = mutableMapOf<String, InkPoint>()
    private var last: InkPoint? = null

    fun clear(): SkydiveInk {
        positions.clear()
        last = null
        return SkydiveInk.Clear
    }

    fun decode(command: JsonObject): SkydiveInk.Mark {
        val text = command.displayText()
        val type = command.str("type")?.substringAfterLast('.')
        val tool = type?.takeIf { it in LABELS } ?: command.str("tool")?.lowercase() ?: if (text == null) "pen" else "text1"
        val label = if (tool in LABELS || (tool !in STROKES && text != null)) text ?: reject("a label without text") else null
        val decoded =
            try {
                points(command, positions[tool] ?: last)
            } catch (error: SkydiveRejected) {
                if (label == null) throw error
                listOf(InkPoint(display.width * 0.06f, display.height * 0.65f))
            }
        val limit = 2f * maxOf(display.width, display.height)
        val size =
            (command["size"] as? JsonPrimitive)?.floatOrNull?.takeIf { it.isFinite() && it > 0 }?.coerceAtMost(limit)
                ?: if (label != null) 26f else 5f
        positions[tool] = decoded.last()
        last = decoded.last()
        return SkydiveInk.Mark(decoded, size, command.str("color") ?: "primary", label, erase = tool == "eraser")
    }

    private fun points(
        command: JsonObject,
        start: InkPoint?,
    ): List<InkPoint> {
        val source =
            command["points"] ?: command["at"] ?: command["origin"] ?: command["point"] ?: command["position"] ?: command["anchor"]
                ?: command.takeIf { "x" in it && "y" in it } ?: reject("ink without points")
        var previous = start
        val decoded =
            pairs(source).map { (x, y) ->
                InkPoint(axis(x, previous?.x), axis(y, previous?.y)).also { previous = it }
            }
        if (decoded.isEmpty()) reject("ink without points")
        return decoded
    }

    private fun pairs(source: JsonElement): List<Pair<JsonElement, JsonElement>> {
        if (source is JsonArray && source.size >= 2 && source.size % 2 == 0 && source.all { it is JsonPrimitive && ',' !in it.content }) {
            return source.chunked(2).map { it[0] to it[1] }
        }
        return (source as? JsonArray ?: listOf(source)).map(::pair)
    }

    private fun pair(point: JsonElement): Pair<JsonElement, JsonElement> =
        when (point) {
            is JsonArray -> {
                if (point.size != 2) reject("a point that is not an x,y pair")
                point[0] to point[1]
            }

            is JsonObject -> {
                (point["x"] ?: reject("a point without x")) to (point["y"] ?: reject("a point without y"))
            }

            is JsonPrimitive -> {
                val parts = point.content.split(',')
                if (parts.size != 2) reject("a point that is not an x,y pair")
                JsonPrimitive(parts[0].trim()) to JsonPrimitive(parts[1].trim())
            }
        }

    private fun axis(
        value: JsonElement,
        previous: Float?,
    ): Float =
        when {
            value is JsonObject && "relative" in value -> {
                relative(previous) + number(value.getValue("relative"))
            }

            value is JsonObject -> {
                number(value["absolute"] ?: reject("a coordinate without a value"))
            }

            value is JsonPrimitive && value.isString && value.content.trim().firstOrNull() in setOf('+', '-') -> {
                relative(previous) + number(JsonPrimitive(value.content.trim()))
            }

            else -> {
                number(value)
            }
        }

    private fun relative(previous: Float?) = previous ?: reject("a relative point with nothing drawn before it")

    private fun number(value: JsonElement) =
        (value as? JsonPrimitive)?.floatOrNull?.takeIf { it.isFinite() && abs(it) <= 1_000_000f }
            ?: reject("a coordinate that is not a number")

    private fun reject(reason: String): Nothing = throw SkydiveRejected(reason)

    private companion object {
        val STROKES = setOf("pen", "pen2", "pen3", "pen4", "pen5", "pen6", "pen7", "eraser")
        val LABELS = setOf("text1", "text", "label")
    }
}
