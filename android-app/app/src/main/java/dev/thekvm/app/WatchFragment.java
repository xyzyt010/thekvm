package dev.thekvm.app;

import android.content.Intent;
import android.os.Bundle;
import android.view.KeyEvent;
import android.view.LayoutInflater;
import android.view.View;
import android.view.ViewGroup;
import android.view.inputmethod.EditorInfo;

import androidx.annotation.NonNull;
import androidx.annotation.Nullable;
import androidx.fragment.app.Fragment;
import androidx.recyclerview.widget.GridLayoutManager;

import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

import dev.thekvm.app.databinding.FragmentWatchBinding;

/**
 * Watch tab: simplex search + play. Search runs the site's own API;
 * tapping a poster (or "Play best match", which plays result one)
 * opens that title's own simplex watch page in the in-app player.
 * Live TV opens the site's live page; YouTube resolves the first
 * result on YouTube's search page and plays it through simplex's
 * embed endpoint, falling back to the YouTube results page itself.
 * The grid span follows the actual width, so phones, foldables and
 * tablets all get full-width poster columns.
 */
public class WatchFragment extends Fragment {

    private FragmentWatchBinding binding;
    private WatchAdapter adapter;
    private final ExecutorService worker = Executors.newSingleThreadExecutor();
    private List<WatchTitle> results = new ArrayList<>();

    @Nullable
    @Override
    public View onCreateView(@NonNull LayoutInflater inflater, @Nullable ViewGroup container,
                             @Nullable Bundle savedInstanceState) {
        binding = FragmentWatchBinding.inflate(inflater, container, false);
        adapter = new WatchAdapter(this::play);
        binding.watchResults.setAdapter(adapter);
        updateSpan();

        binding.watchResults.getViewTreeObserver().addOnGlobalLayoutListener(this::updateSpan);
        binding.watchSearch.setOnClickListener(v -> runSearch(false));
        binding.watchQuery.setOnEditorActionListener((v, actionId, event) -> {
            if (actionId == EditorInfo.IME_ACTION_SEARCH
                    || (event != null && event.getKeyCode() == KeyEvent.KEYCODE_ENTER)) {
                runSearch(false);
                return true;
            }
            return false;
        });
        binding.watchPlayFirst.setOnClickListener(v -> {
            if (!results.isEmpty()) {
                play(results.get(0));
            } else {
                runSearch(true);
            }
        });
        binding.watchLive.setOnClickListener(v ->
                openPlayer(SimplexClient.liveUrl(), getString(R.string.watch_live_tv)));
        binding.watchYoutube.setOnClickListener(v -> runYoutubeFirst());
        return binding.getRoot();
    }

    private void updateSpan() {
        if (binding == null) {
            return;
        }
        int widthPx = binding.watchResults.getWidth();
        if (widthPx <= 0) {
            return;
        }
        float density = getResources().getDisplayMetrics().density;
        int widthDp = (int) (widthPx / Math.max(0.1f, density));
        int span = Math.max(2, Math.min(6, widthDp / 165));
        GridLayoutManager layout = (GridLayoutManager) binding.watchResults.getLayoutManager();
        if (layout == null) {
            binding.watchResults.setLayoutManager(new GridLayoutManager(requireContext(), span));
        } else if (layout.getSpanCount() != span) {
            layout.setSpanCount(span);
        }
    }

    private void runSearch(boolean playFirstWhenReady) {
        String query = binding.watchQuery.getText() == null
                ? "" : binding.watchQuery.getText().toString().trim();
        if (query.isEmpty()) {
            binding.watchStatus.setText(getString(R.string.watch_search_hint));
            return;
        }
        binding.watchStatus.setText(getString(R.string.watch_searching));
        worker.execute(() -> {
            try {
                List<WatchTitle> found = SimplexClient.search(query);
                post(() -> {
                    results = found;
                    adapter.setTitles(found);
                    if (found.isEmpty()) {
                        binding.watchStatus.setText(getString(R.string.watch_no_results));
                    } else {
                        binding.watchStatus.setText(found.size() + " result(s) for \"" + query + "\"");
                        if (playFirstWhenReady) {
                            play(found.get(0));
                        }
                    }
                });
            } catch (Exception error) {
                post(() -> binding.watchStatus.setText(getString(R.string.watch_failed)));
            }
        });
    }

    private void runYoutubeFirst() {
        String query = binding.watchQuery.getText() == null
                ? "" : binding.watchQuery.getText().toString().trim();
        if (query.isEmpty()) {
            binding.watchStatus.setText(getString(R.string.watch_search_hint));
            return;
        }
        binding.watchStatus.setText(getString(R.string.watch_searching));
        worker.execute(() -> {
            try {
                String videoId = SimplexClient.youtubeFirstVideoId(query);
                post(() -> {
                    if (videoId != null) {
                        openPlayer(SimplexClient.youtubeEmbedUrl(videoId), query);
                    } else {
                        // Fallback: YouTube's own results page in-player.
                        try {
                            openPlayer(SimplexClient.youtubeSearchUrl(query), query);
                        } catch (Exception ignored) {
                            binding.watchStatus.setText(getString(R.string.watch_failed));
                        }
                    }
                });
            } catch (Exception error) {
                post(() -> binding.watchStatus.setText(getString(R.string.watch_failed)));
            }
        });
    }

    private void play(WatchTitle title) {
        openPlayer(SimplexClient.watchUrl(title), title.title);
    }

    private void openPlayer(String url, String title) {
        Intent intent = new Intent(requireContext(), PlayerActivity.class);
        intent.putExtra(PlayerActivity.EXTRA_URL, url);
        intent.putExtra(PlayerActivity.EXTRA_TITLE, title);
        startActivity(intent);
    }

    private void post(Runnable runnable) {
        if (getActivity() != null) {
            getActivity().runOnUiThread(() -> {
                if (binding != null) {
                    runnable.run();
                }
            });
        }
    }

    @Override
    public void onDestroyView() {
        worker.shutdownNow();
        binding = null;
        super.onDestroyView();
    }
}
