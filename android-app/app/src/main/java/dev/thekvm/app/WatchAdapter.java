package dev.thekvm.app;

import android.graphics.Bitmap;
import android.graphics.BitmapFactory;
import android.os.Handler;
import android.os.Looper;
import android.util.LruCache;
import android.view.LayoutInflater;
import android.view.ViewGroup;

import androidx.annotation.NonNull;
import androidx.recyclerview.widget.RecyclerView;

import java.io.InputStream;
import java.net.HttpURLConnection;
import java.net.URL;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

import dev.thekvm.app.databinding.ItemWatchBinding;

/**
 * Poster grid for simplex search results. Posters load on a small
 * executor into a byte-budgeted memory cache (no image library — the
 * app stays small), tagged by URL so recycled holders never show a
 * stale poster.
 */
final class WatchAdapter extends RecyclerView.Adapter<WatchAdapter.Holder> {

    interface Listener {
        void onPlay(WatchTitle title);
    }

    private final Listener listener;
    private List<WatchTitle> titles = new ArrayList<>();
    private final ExecutorService loader = Executors.newFixedThreadPool(4);
    private final Handler main = new Handler(Looper.getMainLooper());
    private final LruCache<String, Bitmap> cache = new LruCache<String, Bitmap>(24 * 1024) {
        @Override
        protected int sizeOf(String key, Bitmap value) {
            return value.getByteCount() / 1024;
        }
    };

    WatchAdapter(Listener listener) {
        this.listener = listener;
    }

    void setTitles(List<WatchTitle> next) {
        titles = next == null ? new ArrayList<>() : next;
        notifyDataSetChanged();
    }

    @NonNull
    @Override
    public Holder onCreateViewHolder(@NonNull ViewGroup parent, int viewType) {
        ItemWatchBinding binding = ItemWatchBinding.inflate(
                LayoutInflater.from(parent.getContext()), parent, false);
        return new Holder(binding);
    }

    @Override
    public void onBindViewHolder(@NonNull Holder holder, int position) {
        WatchTitle title = titles.get(position);
        holder.binding.watchTitle.setText(title.title);
        holder.binding.watchMeta.setText(title.metaLine());
        holder.binding.getRoot().setOnClickListener(v -> listener.onPlay(title));
        bindPoster(holder, SimplexClient.posterUrl(title.posterPath));
    }

    @Override
    public int getItemCount() {
        return titles.size();
    }

    private void bindPoster(Holder holder, String url) {
        holder.binding.watchPoster.setImageBitmap(null);
        holder.binding.watchPoster.setTag(url);
        if (url == null) {
            return;
        }
        Bitmap cached = cache.get(url);
        if (cached != null) {
            holder.binding.watchPoster.setImageBitmap(cached);
            return;
        }
        loader.execute(() -> {
            Bitmap bitmap = decode(url);
            if (bitmap == null) {
                return;
            }
            cache.put(url, bitmap);
            main.post(() -> {
                if (url.equals(holder.binding.watchPoster.getTag())) {
                    holder.binding.watchPoster.setImageBitmap(bitmap);
                }
            });
        });
    }

    private static Bitmap decode(String url) {
        try {
            HttpURLConnection connection = (HttpURLConnection) new URL(url).openConnection();
            connection.setConnectTimeout(10_000);
            connection.setReadTimeout(15_000);
            try (InputStream stream = connection.getInputStream()) {
                return BitmapFactory.decodeStream(stream);
            } finally {
                connection.disconnect();
            }
        } catch (Exception ignored) {
            return null;
        }
    }

    static final class Holder extends RecyclerView.ViewHolder {
        final ItemWatchBinding binding;

        Holder(ItemWatchBinding binding) {
            super(binding.getRoot());
            this.binding = binding;
        }
    }
}
