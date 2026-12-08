package io.github.l1ear.lucidesk;

import android.view.View;

import androidx.core.graphics.Insets;
import androidx.core.view.ViewCompat;
import androidx.core.view.WindowCompat;
import androidx.core.view.WindowInsetsCompat;

import com.journeyapps.barcodescanner.CaptureActivity;
import com.journeyapps.barcodescanner.DecoratedBarcodeView;

public final class PortraitScannerActivity extends CaptureActivity {
    @Override
    protected DecoratedBarcodeView initializeContent() {
        WindowCompat.setDecorFitsSystemWindows(getWindow(), false);
        setContentView(R.layout.lucidesk_scanner);

        View chrome = findViewById(R.id.scanner_chrome);
        WindowCompat.getInsetsController(getWindow(), chrome).setAppearanceLightNavigationBars(false);
        int horizontal = chrome.getPaddingLeft();
        int top = chrome.getPaddingTop();
        int bottom = chrome.getPaddingBottom();
        ViewCompat.setOnApplyWindowInsetsListener(chrome, (view, windowInsets) -> {
            Insets safeArea = windowInsets.getInsets(
                WindowInsetsCompat.Type.systemBars() | WindowInsetsCompat.Type.displayCutout()
            );
            view.setPadding(
                horizontal + safeArea.left, top + safeArea.top,
                horizontal + safeArea.right, bottom + safeArea.bottom
            );
            return windowInsets;
        });
        ViewCompat.requestApplyInsets(chrome);
        findViewById(R.id.scanner_back).setOnClickListener(view -> finish());
        return findViewById(R.id.scanner_barcode);
    }
}
