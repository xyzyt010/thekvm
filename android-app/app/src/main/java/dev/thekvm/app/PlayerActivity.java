package dev.thekvm.app;

import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.webkit.WebChromeClient;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.webkit.WebViewClient;

import androidx.appcompat.app.AppCompatActivity;

import dev.thekvm.app.databinding.ActivityPlayerBinding;

/**
 * Full-screen in-app player for simplex pages (watch pages, live TV,
 * the YouTube embed page). The page is the site's own — this activity
 * only hosts it: no UI of the site is altered, and "Open in browser"
 * hands the same URL to the system browser as the fallback.
 */
public class PlayerActivity extends AppCompatActivity {

    public static final String EXTRA_URL = "url";
    public static final String EXTRA_TITLE = "title";

    private ActivityPlayerBinding binding;
    private String currentUrl = "";

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        binding = ActivityPlayerBinding.inflate(getLayoutInflater());
        setContentView(binding.getRoot());

        currentUrl = getIntent().getStringExtra(EXTRA_URL);
        if (currentUrl == null || currentUrl.isEmpty()) {
            finish();
            return;
        }
        String title = getIntent().getStringExtra(EXTRA_TITLE);
        binding.playerTitle.setText(title == null ? "" : title);

        WebView web = binding.playerWeb;
        WebSettings settings = web.getSettings();
        settings.setJavaScriptEnabled(true);
        settings.setDomStorageEnabled(true);
        settings.setMediaPlaybackRequiresUserGesture(false);
        settings.setSupportZoom(true);
        settings.setBuiltInZoomControls(true);
        settings.setDisplayZoomControls(false);
        web.setWebViewClient(new WebViewClient());
        web.setWebChromeClient(new WebChromeClient());

        binding.playerClose.setOnClickListener(v -> finish());
        binding.playerBrowser.setOnClickListener(v -> {
            Intent browser = new Intent(Intent.ACTION_VIEW, Uri.parse(currentUrl));
            browser.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
            startActivity(browser);
        });

        web.loadUrl(currentUrl);
    }

    @Override
    protected void onPause() {
        super.onPause();
        if (binding != null) {
            binding.playerWeb.onPause();
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (binding != null) {
            binding.playerWeb.onResume();
        }
    }

    @Override
    protected void onDestroy() {
        if (binding != null) {
            binding.playerWeb.destroy();
        }
        super.onDestroy();
    }

    @Override
    public void onBackPressed() {
        if (binding != null && binding.playerWeb.canGoBack()) {
            binding.playerWeb.goBack();
        } else {
            super.onBackPressed();
        }
    }
}
