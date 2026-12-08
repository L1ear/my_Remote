package io.github.l1ear.lucidesk;

import android.net.Uri;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

record AppUpdate(String tag, long versionCode, Uri apk, String notes) {
    static final String RELEASES = "https://github.com/L1ear/my_Remote/releases";
    private static final String LATEST = "https://api.github.com/repos/L1ear/my_Remote/releases/latest";
    private static final String APK_NAME = "my-remote-android.apk";
    private static final Pattern TAG = Pattern.compile(
        "v([0-9]{1,4})\\.([0-9]{1,3})\\.([0-9]{1,3})(?:[-+][0-9A-Za-z.-]+)?"
    );

    static AppUpdate check(String mirrorPrefix) throws IOException, JSONException {
        HttpURLConnection connection = (HttpURLConnection) URI.create(LATEST).toURL().openConnection();
        connection.setConnectTimeout(6000);
        connection.setReadTimeout(6000);
        connection.setInstanceFollowRedirects(false);
        connection.setRequestProperty("Accept", "application/vnd.github+json");
        connection.setRequestProperty("User-Agent", "Lucidesk-Android");
        try {
            if (connection.getResponseCode() != HttpURLConnection.HTTP_OK) {
                throw new IOException("GitHub release request failed");
            }
            try (InputStream response = connection.getInputStream()) {
                ByteArrayOutputStream bytes = new ByteArrayOutputStream();
                byte[] buffer = new byte[8192];
                int size;
                while ((size = response.read(buffer)) != -1) {
                    if (bytes.size() + size > 1_048_576) throw new IOException("Release response too large");
                    bytes.write(buffer, 0, size);
                }
                return fromRelease(
                    new JSONObject(new String(bytes.toByteArray(), StandardCharsets.UTF_8)),
                    mirrorPrefix
                );
            }
        } finally {
            connection.disconnect();
        }
    }

    static AppUpdate fromRelease(JSONObject release, String mirrorPrefix) throws JSONException {
        String tag = release.getString("tag_name");
        Matcher match = TAG.matcher(tag);
        if (!match.matches()) throw new JSONException("Invalid release tag");
        long version = Long.parseLong(match.group(1)) * 1_000_000
            + Long.parseLong(match.group(2)) * 1_000 + Long.parseLong(match.group(3));
        String notes = release.optString("body", "").trim();
        JSONArray assets = release.getJSONArray("assets");
        for (int index = 0; index < assets.length(); index++) {
            JSONObject asset = assets.getJSONObject(index);
            if (APK_NAME.equals(asset.optString("name")) && "uploaded".equals(asset.optString("state"))) {
                String rawUrl = RELEASES + "/download/" + Uri.encode(tag) + "/" + APK_NAME;
                String cleanMirror = mirrorPrefix == null ? "" : mirrorPrefix.trim();
                String finalUrl = (cleanMirror.startsWith("https://"))
                    ? (cleanMirror.endsWith("/") ? cleanMirror + rawUrl : cleanMirror + "/" + rawUrl)
                    : rawUrl;
                return new AppUpdate(tag, version, Uri.parse(finalUrl), notes);
            }
        }
        return new AppUpdate(tag, version, null, notes);
    }
}
