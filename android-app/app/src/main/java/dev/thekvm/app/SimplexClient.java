package dev.thekvm.app;

import org.json.JSONArray;
import org.json.JSONObject;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.net.HttpURLConnection;
import java.net.URL;
import java.net.URLEncoder;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Client for the user's simplex streaming site (movies, TV, live TV).
 * The site is a React SPA; every URL below is one of its own routes —
 * nothing about the site's UI is changed, the app simply opens its
 * pages in the in-app player:
 *
 *   search:  GET  /api/media/search?q=…        (TMDB-shaped JSON)
 *   watch:   /watch/{id}?type=movie
 *            /watch/{id}?type=tv&s=1&e=1
 *   live:    /live
 *   youtube: GET  /api/youtube/embed?videoId=… (the site's embed page)
 *
 * "First match" playback runs the site's own search and plays result
 * number one; YouTube takes the first video id from YouTube's own
 * search page and plays it through the site's embed endpoint, falling
 * back to the plain YouTube results page when scraping finds nothing.
 */
final class SimplexClient {

    static final String BASE = "https://simplex.yellod.dpdns.org";

    private SimplexClient() {}

    static List<WatchTitle> search(String query) throws Exception {
        String url = BASE + "/api/media/search?q="
                + URLEncoder.encode(query, StandardCharsets.UTF_8.name());
        String body = get(url);
        JSONObject root = new JSONObject(body);
        JSONArray results = root.optJSONArray("results");
        List<WatchTitle> out = new ArrayList<>();
        if (results == null) {
            return out;
        }
        for (int i = 0; i < results.length(); i++) {
            JSONObject item = results.optJSONObject(i);
            if (item == null) {
                continue;
            }
            String type = item.optString("media_type", "movie");
            if (!"movie".equals(type) && !"tv".equals(type)) {
                continue;
            }
            String title = item.optString("title", "");
            if (title.isEmpty()) {
                title = item.optString("name", "Untitled");
            }
            String date = item.optString("release_date", "");
            if (date.isEmpty()) {
                date = item.optString("first_air_date", "");
            }
            String year = date.length() >= 4 ? date.substring(0, 4) : "";
            out.add(new WatchTitle(
                    item.optLong("id", 0),
                    title,
                    type,
                    year,
                    item.optDouble("vote_average", 0),
                    item.optString("poster_path", "")));
        }
        return out;
    }

    static String watchUrl(WatchTitle title) {
        if ("tv".equals(title.mediaType)) {
            return BASE + "/watch/" + title.id + "?type=tv&s=1&e=1";
        }
        return BASE + "/watch/" + title.id + "?type=movie";
    }

    static String liveUrl() {
        return BASE + "/live";
    }

    static String posterUrl(String posterPath) {
        if (posterPath == null || posterPath.isEmpty()) {
            return null;
        }
        return "https://image.tmdb.org/t/p/w500" + posterPath;
    }

    /** First video id on YouTube's own search page, or null. */
    static String youtubeFirstVideoId(String query) throws Exception {
        String url = "https://www.youtube.com/results?search_query="
                + URLEncoder.encode(query, StandardCharsets.UTF_8.name());
        String body = get(url);
        Matcher matcher = Pattern.compile("\"videoId\":\"([A-Za-z0-9_-]{11})\"").matcher(body);
        return matcher.find() ? matcher.group(1) : null;
    }

    static String youtubeEmbedUrl(String videoId) {
        return BASE + "/api/youtube/embed?videoId=" + videoId + "&autoplay=1&mute=1";
    }

    static String youtubeSearchUrl(String query) throws Exception {
        return "https://www.youtube.com/results?search_query="
                + URLEncoder.encode(query, StandardCharsets.UTF_8.name());
    }

    private static String get(String spec) throws Exception {
        HttpURLConnection connection = (HttpURLConnection) new URL(spec).openConnection();
        connection.setConnectTimeout(15_000);
        connection.setReadTimeout(20_000);
        connection.setRequestProperty("User-Agent",
                "Mozilla/5.0 (Linux; Android 13) AppleWebKit/537.36 Chrome/120 Mobile Safari/537.36");
        connection.setRequestProperty("Accept-Language", "en-US,en;q=0.9");
        try (BufferedReader reader = new BufferedReader(
                new InputStreamReader(connection.getInputStream(), StandardCharsets.UTF_8))) {
            StringBuilder body = new StringBuilder();
            char[] buffer = new char[8192];
            int read;
            while ((read = reader.read(buffer)) != -1) {
                body.append(buffer, 0, read);
            }
            return body.toString();
        } finally {
            connection.disconnect();
        }
    }
}
