package io.github.colonelpanic8.freefall.wear

import android.app.PendingIntent
import android.graphics.drawable.Icon
import androidx.wear.watchface.complications.data.ComplicationData
import androidx.wear.watchface.complications.data.ComplicationType
import androidx.wear.watchface.complications.data.MonochromaticImage
import androidx.wear.watchface.complications.data.MonochromaticImageComplicationData
import androidx.wear.watchface.complications.data.PlainComplicationText
import androidx.wear.watchface.complications.data.ShortTextComplicationData
import androidx.wear.watchface.complications.data.SmallImage
import androidx.wear.watchface.complications.data.SmallImageComplicationData
import androidx.wear.watchface.complications.data.SmallImageType
import androidx.wear.watchface.complications.datasource.ComplicationRequest
import androidx.wear.watchface.complications.datasource.SuspendingComplicationDataSourceService

/** Tapping the complication opens Freefall already listening. */
class AskComplicationService : SuspendingComplicationDataSourceService() {
    override fun getPreviewData(type: ComplicationType): ComplicationData? = data(type, tap = null)

    override suspend fun onComplicationRequest(request: ComplicationRequest): ComplicationData? =
        data(
            request.complicationType,
            PendingIntent.getActivity(
                this,
                0,
                MainActivity.listenIntent(this),
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
            ),
        )

    private fun data(
        type: ComplicationType,
        tap: PendingIntent?,
    ): ComplicationData? {
        val icon = Icon.createWithResource(this, R.drawable.ic_stat_freefall)
        val mark = MonochromaticImage.Builder(icon).build()
        val description = PlainComplicationText.Builder(getString(R.string.complication_label)).build()
        return when (type) {
            ComplicationType.SHORT_TEXT -> {
                ShortTextComplicationData
                    .Builder(PlainComplicationText.Builder(getString(R.string.complication_text)).build(), description)
                    .setMonochromaticImage(mark)
                    .setTapAction(tap)
                    .build()
            }

            ComplicationType.MONOCHROMATIC_IMAGE -> {
                MonochromaticImageComplicationData.Builder(mark, description).setTapAction(tap).build()
            }

            ComplicationType.SMALL_IMAGE -> {
                SmallImageComplicationData
                    .Builder(SmallImage.Builder(icon, SmallImageType.ICON).build(), description)
                    .setTapAction(tap)
                    .build()
            }

            else -> {
                null
            }
        }
    }
}
