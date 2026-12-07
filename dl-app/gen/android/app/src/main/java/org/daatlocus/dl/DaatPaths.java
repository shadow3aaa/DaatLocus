package org.daatlocus.dl;

import android.app.Activity;

public final class DaatPaths {
    public static String paths(Activity activity) {
        return activity.getFilesDir().getAbsolutePath() + "\n"
                + activity.getApplicationInfo().nativeLibraryDir + "\n"
                + activity.getCacheDir().getAbsolutePath();
    }
}
