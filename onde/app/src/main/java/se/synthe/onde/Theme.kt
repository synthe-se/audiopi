package se.synthe.onde

import android.os.Build
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.MaterialExpressiveTheme
import androidx.compose.material3.MotionScheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.dynamicDarkColorScheme
import androidx.compose.material3.dynamicLightColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext

/** maison's and iris's palette: petrol, cream, the cheeks, the two wave accents. */
object Brand {
    val Petrol = Color(0xFF0E5E68)
    val PetrolDeep = Color(0xFF07363C)
    val Cream = Color(0xFFF2F0EA)
    val Cheek = Color(0xFFE6A49A)
    val Salmon = Color(0xFFE98B79)
    val Blue = Color(0xFF6F93D9)
}

private val Light = lightColorScheme(
    primary = Brand.Petrol,
    onPrimary = Brand.Cream,
    primaryContainer = Color(0xFFB4E8EF),
    onPrimaryContainer = Brand.PetrolDeep,
    secondary = Brand.Salmon,
    tertiary = Brand.Blue,
    background = Brand.Cream,
    surface = Brand.Cream,
)

private val Dark = darkColorScheme(
    primary = Color(0xFF86D0DA),
    onPrimary = Brand.PetrolDeep,
    primaryContainer = Brand.Petrol,
    onPrimaryContainer = Brand.Cream,
    secondary = Brand.Salmon,
    tertiary = Brand.Blue,
)

/** Material 3 Expressive: the wallpaper's colours where Android offers them, springy motion. */
@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
fun OndeTheme(content: @Composable () -> Unit) {
    val dark = isSystemInDarkTheme()
    val context = LocalContext.current
    val colors = when {
        Build.VERSION.SDK_INT >= 31 && dark -> dynamicDarkColorScheme(context)
        Build.VERSION.SDK_INT >= 31 -> dynamicLightColorScheme(context)
        dark -> Dark
        else -> Light
    }
    MaterialExpressiveTheme(colorScheme = colors, motionScheme = MotionScheme.expressive(), content = content)
}
