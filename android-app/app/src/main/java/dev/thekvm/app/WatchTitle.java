package dev.thekvm.app;

/** One movie/TV search result from the simplex catalogue. */
final class WatchTitle {
    final long id;
    final String title;
    final String mediaType; // "movie" or "tv"
    final String year;
    final double rating;
    final String posterPath;

    WatchTitle(long id, String title, String mediaType, String year, double rating,
               String posterPath) {
        this.id = id;
        this.title = title;
        this.mediaType = mediaType;
        this.year = year;
        this.rating = rating;
        this.posterPath = posterPath;
    }

    String metaLine() {
        String kind = "tv".equals(mediaType) ? "TV show" : "Movie";
        String yearPart = year == null || year.isEmpty() ? "" : year + " · ";
        String ratingPart = rating > 0 ? "★ " + String.format(java.util.Locale.US, "%.1f", rating) + " · " : "";
        return yearPart + ratingPart + kind;
    }
}
