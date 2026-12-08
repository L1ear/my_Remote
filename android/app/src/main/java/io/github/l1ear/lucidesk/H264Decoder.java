package io.github.l1ear.lucidesk;

import android.media.Image;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.os.Build;

import java.io.IOException;
import java.nio.ByteBuffer;

/**
 * Low-latency Android MediaCodec hardware H.264 Annex-B decoder.
 * Decodes to YUV_420_888 Image planes and blits directly into the shared ARGB pixel array
 * via Rust JNI (`NativeSession.nativeYuv420ToArgb`), honoring dirty-rect hints so static
 * 4:4:4 lossless text regions stay crisp.
 */
final class H264Decoder {
    private MediaCodec codec;
    private int configuredW;
    private int configuredH;
    private boolean sawKeyframe;
    private long ptsUs;
    private volatile double lastDecodeMs;

    double lastDecodeMs() {
        return lastDecodeMs;
    }

    synchronized boolean decodeIntoArgb(
        int encW,
        int encH,
        int screenW,
        int screenH,
        byte[] annexB,
        boolean isKeyframe,
        int[] dirtyRects,
        int[] outArgb
    ) {
        if (annexB == null || annexB.length == 0 || encW < 16 || encH < 16) {
            return false;
        }
        long startNs = System.nanoTime();
        try {
            if (codec == null || configuredW != encW || configuredH != encH) {
                releaseInternal();
                if (!isKeyframe) {
                    // Wait for next IDR with SPS+PPS before initializing decoder.
                    return false;
                }
                initCodec(encW, encH);
            }
            if (!sawKeyframe) {
                if (!isKeyframe) return false;
                sawKeyframe = true;
            }

            int inIdx = codec.dequeueInputBuffer(15_000);
            if (inIdx < 0) return false;
            ByteBuffer inBuf = codec.getInputBuffer(inIdx);
            if (inBuf == null || inBuf.capacity() < annexB.length) {
                codec.queueInputBuffer(inIdx, 0, 0, 0, 0);
                return false;
            }
            inBuf.clear();
            inBuf.put(annexB);
            ptsUs += 16_667L;
            int flags = isKeyframe ? MediaCodec.BUFFER_FLAG_KEY_FRAME : 0;
            codec.queueInputBuffer(inIdx, 0, annexB.length, ptsUs, flags);

            MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
            boolean decodedAny = false;
            for (int tries = 0; tries < 6; tries++) {
                int outIdx = codec.dequeueOutputBuffer(info, tries == 0 ? 20_000 : 2_000);
                if (outIdx >= 0) {
                    try (Image img = codec.getOutputImage(outIdx)) {
                        if (img != null && img.getPlanes().length >= 3) {
                            Image.Plane y = img.getPlanes()[0];
                            Image.Plane u = img.getPlanes()[1];
                            Image.Plane v = img.getPlanes()[2];
                            int imgW = Math.min(encW, img.getWidth());
                            int imgH = Math.min(encH, img.getHeight());
                            if (NativeSession.nativeYuv420ToArgb(
                                y.getBuffer(),
                                y.getRowStride(),
                                u.getBuffer(),
                                v.getBuffer(),
                                u.getRowStride(),
                                u.getPixelStride(),
                                imgW,
                                imgH,
                                screenW,
                                screenH,
                                dirtyRects,
                                outArgb
                            )) {
                                decodedAny = true;
                            }
                        }
                    } finally {
                        codec.releaseOutputBuffer(outIdx, false);
                    }
                    break;
                } else if (outIdx == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    // Format resolved, loop once more to fetch decoded frame.
                    continue;
                } else {
                    break;
                }
            }
            if (decodedAny) {
                lastDecodeMs = (System.nanoTime() - startNs) / 1_000_000.0;
            }
            return decodedAny;
        } catch (RuntimeException | IOException error) {
            releaseInternal();
            throw new IllegalStateException("MediaCodec H.264 decode failed", error);
        }
    }

    private void initCodec(int width, int height) throws IOException {
        MediaCodec mc = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC);
        MediaFormat fmt = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height);
        fmt.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatYUV420Flexible);
        if (Build.VERSION.SDK_INT >= 30) {
            fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1);
        }
        mc.configure(fmt, null, null, 0);
        mc.start();
        codec = mc;
        configuredW = width;
        configuredH = height;
        sawKeyframe = false;
    }

    synchronized void release() {
        releaseInternal();
    }

    private void releaseInternal() {
        if (codec != null) {
            try {
                codec.stop();
            } catch (RuntimeException ignored) {}
            try {
                codec.release();
            } catch (RuntimeException ignored) {}
            codec = null;
        }
        configuredW = 0;
        configuredH = 0;
        sawKeyframe = false;
    }
}
