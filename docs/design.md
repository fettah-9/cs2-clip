# cs2-clip tasarımı

Tarih: 2026-12-19. Durum: onaylandı.

## Amaç

CS2 oynarken kısayola basınca son 60 saniyeyi kaydeden, oyuna yük bindirmeyen bir Windows uygulaması. Klipler ayrı bir pencerede görüntülenir ve düzenlenir.

## Hedef sistem

Windows 11, RTX 3050 Laptop (NVENC), 1920x1080 144 Hz, 16 GB RAM.

## Kaydedici

- Tray'de çalışır. Yalnızca `cs2.exe` açıkken kaydeder, kapanınca durur ve RAM'i bırakır. Menü: Düzenle, Klasörü aç, Duraklat, Çıkış.
- `Alt+F10` son 60 saniyeyi kaydeder ve kısa bir ses çalar. Buffer dolmadıysa eldeki kısım kaydedilir.
- Görüntü: DXGI Desktop Duplication, 1080p 60 FPS, H.264 NVENC, 20 Mbps, en fazla 0,5 saniyelik keyframe aralığı.
- Ses kanalı 1: sistem sesi (WASAPI loopback). Ses kanalı 2: mikrofon.
- Sıkıştırılmış paketler RAM'de tutulur (yaklaşık 150 MB). Diske yalnızca kısayola basılınca yazılır.
- Çıktı: `Videos\CS2 Clips\YYYY-MM-DD_HH-MM-SS.mp4`.

## Düzenleyici

- Ayrı pencere (WebView2), yalnızca açılınca kaynak kullanır.
- Galeri: klasördeki tüm klipler küçük resimle, en yenisi üstte. Dışa aktarılanlar "düzenlendi" etiketi taşır.
- Sağ tık: yeniden adlandır, sil (Geri Dönüşüm Kutusu'na).
- Klip ekranı: önizleme, baştan ve sondan kesme, oyun ve mikrofon için ayrı ses düzeyi (%0-200) ve susturma.
- Dışa aktarma yeni dosya yazar. Video yeniden sıkıştırılmaz, iki ses tek kanalda birleşir. Başlangıç en yakın keyframe'e kayar.

## Yapılmayacaklar

- Kill algılama yok.
- Oyuna inject, hook veya bellek okuma yok.

## Bilinen sınırlar

- Ekran kaydedilir; alt-tab yapılırsa masaüstü de klibe girer.
- Discord'daki diğer kişilerin sesi sistem sesi kanalında kalır.

## Yaklaşımlar

- **Rust (seçilen):** tek küçük exe, düşük RAM, ek program gerektirmez.
- **C#:** daha hızlı geliştirilir, daha çok RAM kullanır.
- **ffmpeg'i arkada çalıştırmak:** en kolayı, ancak sistem sesini doğrudan yakalayamaz.
