// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.util.Size
import androidx.camera.compose.CameraXViewfinder
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.core.SurfaceRequest
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.lifecycle.awaitInstance
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.material3.Button
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.compose.LifecycleResumeEffect
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.util.concurrent.Executors
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.awaitCancellation

internal fun cameraGranted(context: Context) =
    context.checkSelfPermission(Manifest.permission.CAMERA) == PackageManager.PERMISSION_GRANTED

/** The camera, until it reads a pairing code. */
@Composable
internal fun ScanScreen(onPaste: () -> Unit) {
    val context = LocalContext.current
    val hasCamera = remember { context.packageManager.hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY) }
    var granted by remember { mutableStateOf(cameraGranted(context)) }
    var broken by remember { mutableStateOf(false) }
    // The permission may have changed in the settings.
    LifecycleResumeEffect(Unit) {
        granted = cameraGranted(context)
        onPauseOrDispose {}
    }
    Page(R.string.pair_scan) {
        val problem = when {
            !hasCamera -> R.string.scan_no_camera
            !granted -> R.string.scan_no_permission
            broken -> R.string.scan_camera_failed
            else -> null
        }
        if (problem == null) {
            Scanner { broken = true }
        } else {
            Line(problem)
            if (hasCamera && !granted) {
                TextAction(stringResource(R.string.action_open_settings), { openAppSettings(context) })
            }
            Button(onPaste) { Text(stringResource(R.string.pair_paste)) }
        }
    }
}

@Composable
private fun Scanner(onBroken: () -> Unit) {
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    var surface by remember { mutableStateOf<SurfaceRequest?>(null) }
    var otherCode by remember { mutableStateOf(false) }
    val executor = remember { Executors.newSingleThreadExecutor() }
    DisposableEffect(executor) { onDispose { executor.shutdown() } }

    LaunchedEffect(owner) {
        // Both only on the main thread. A result that arrives after the screen is gone does nothing.
        var done = false
        val preview = Preview.Builder().build()
        preview.setSurfaceProvider { surface = it }
        val analysis = ImageAnalysis.Builder()
            .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
            // The default of 640x480 is too coarse for a long link.
            .setResolutionSelector(
                ResolutionSelector.Builder()
                    .setResolutionStrategy(
                        ResolutionStrategy(
                            Size(1280, 720),
                            ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER,
                        ),
                    )
                    .build(),
            )
            .build()
        analysis.setAnalyzer(executor) { image ->
            val code = image.use(::read) ?: return@setAnalyzer
            context.mainExecutor.execute {
                val link = pairingLink(code)
                if (link == null) {
                    otherCode = true
                } else if (!done) {
                    done = true
                    analysis.clearAnalyzer()
                    NodeRunner.pair(link)
                }
            }
        }
        var provider: ProcessCameraProvider? = null
        try {
            provider = bind(context, owner, preview, analysis)
            awaitCancellation()
        } catch (e: CancellationException) {
            throw e
        } catch (@Suppress("TooGenericExceptionCaught") _: Exception) {
            onBroken()
        } finally {
            done = true
            analysis.clearAnalyzer()
            provider?.unbind(preview, analysis)
        }
    }

    Line(R.string.scan_hint)
    val height = with(LocalDensity.current) { LocalWindowInfo.current.containerSize.height.toDp() }
    surface?.let {
        CameraXViewfinder(it, Modifier.fillMaxWidth().height(height * 0.6f))
    }
    if (otherCode) {
        Text(stringResource(R.string.scan_other_code))
    }
}

private suspend fun bind(
    context: Context,
    owner: LifecycleOwner,
    preview: Preview,
    analysis: ImageAnalysis,
): ProcessCameraProvider {
    val provider = ProcessCameraProvider.awaitInstance(context)
    val camera = listOf(CameraSelector.DEFAULT_BACK_CAMERA, CameraSelector.DEFAULT_FRONT_CAMERA)
        .first(provider::hasCamera)
    provider.bindToLifecycle(owner, camera, preview, analysis)
    return provider
}

/** The code in the luminance plane, or null, also for a frame that cannot be read. */
private fun read(image: ImageProxy): String? = try {
    val plane = image.planes[0]
    val stride = plane.rowStride
    // The last row may be shorter than the stride.
    val bytes = ByteArray(stride * image.height)
    val buffer = plane.buffer
    buffer.get(bytes, 0, minOf(buffer.remaining(), bytes.size))
    decodeQr(bytes, stride, image.width, image.height)
} catch (@Suppress("TooGenericExceptionCaught") _: RuntimeException) {
    null
}
