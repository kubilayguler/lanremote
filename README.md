# LanRemote

LAN üzerinden iki Windows PC arasında uzaktan kontrol (Rust prototipi).

- **video modu**: fare + klavye + ekran yansıtma (H.264, hedef 1080p @ 60 fps)
- **input modu**: yalnızca fare + klavye (ekran gönderilmez)

Çerçevesiz pencere; üst ortada minimal navbar: FPS, gecikme (RTT), paket kaybı
(yeşil/sarı/kırmızı) + küçült / büyüt / tam ekran / kapat. Video modunda navbar,
fare üst kenara gelince görünür.

| Metrik | Yeşil | Sarı | Kırmızı |
|---|---|---|---|
| FPS | ≥ 55 | 30–54 | < 30 |
| Görüntü gecikmesi (yakalama → çözme) | < 35 ms | 35–70 ms | > 70 ms |
| RTT (yalnızca fare/klavye modunda) | < 10 ms | 10–30 ms | > 30 ms |
| Ağ kaybı (yeniden gönderimden önce) | < %0.5 | %0.5–2 | > %2 |

Navbar'daki sayıların üzerine gelince ayrıntılar görünür: RTT, kodlama/çözme süresi,
hedef ve gerçek bitrate, istenen/yeniden gönderilen paket, atlanan kare.

## Kullanım

1. `lanremote.exe` dosyasını iki bilgisayara kopyala ve ikisinde de çift tıkla aç.
   Tek dosya yeterli: video bileşeni (Cisco OpenH264) ilk açılışta Cisco'dan indirilir
   (`%LOCALAPPDATA%\LanRemote`).
2. Windows güvenlik duvarı ilk açılışta izin isterse **Özel ağlar** için izin ver.
   Sormazsa: menü > Gelişmiş > *Güvenlik duvarı izni ekle*.
3. Bilgisayarlar birbirini menüde otomatik görür. Karşı PC'nin yanındaki **Bağlan**'a tıkla.
4. İlk bağlantıda karşı PC'de "*X bu bilgisayarı kontrol etmek istiyor*" kartı çıkar:
   **İzin ver**. Cihaz hatırlanır; sonraki bağlantılar tek tıkla, onaysız açılır.

Menüde: mod (*Ekran + kontrol* / *Sadece fare/klavye*), IP ile manuel bağlantı,
aktif oturumu kesme, *Eşleşmeleri sıfırla*. Menü penceresi açık kaldıkça bu PC'ye bağlanılabilir.

Uzak pencerede:
- **Ctrl+Alt+Shift**: kontrolü aç/kapat (klavye ve fare yakalama).
- Win tuşu ve Alt+Tab da host'a gider. Ctrl+Alt+Del gönderilemez (Windows güvenlik tuşu).
- Kenarlardan sürükleyerek pencere boyutlanır, navbar'dan sürükleyerek taşınır.

## Otomatik güncelleme

Repo özel olduğu için güncelleme kontrolü bir GitHub token'ı ister (exe'ye gömülü değildir):
GitHub > Settings > Developer settings > Fine-grained tokens; yalnızca bu repo,
**Contents: Read-only**. Token'ı her PC'de `%LOCALAPPDATA%\LanRemote\update_token.txt`
dosyasına yaz (ya da `LANREMOTE_UPDATE_TOKEN` ortam değişkeni). Açılışta `latest` release'teki
commit farklıysa progress bar ile indirir, exe'yi değiştirir ve yeniden başlar.
Token yoksa kontrol sessizce atlanır. Yerel `cargo build` exe'leri güncellenmez.

## Derleme (Visual Studio gerekmez)

```powershell
powershell -ExecutionPolicy Bypass -File setup.ps1
```

Rust GNU toolchain ve `llvm-tools` kurar, `target\release\lanremote.exe` üretir.

Portlar: TCP+UDP 7070 (bağlantı, video), UDP 7071 (keşif yayını).

## Pano (LAN Pano)

Menünün altındaki **Panoyu aç** butonu, metin / resim / dosya paylaşım panosunu açar.

- Bağlıyken butona hangi bilgisayarda basılırsa basılsın pano **iki bilgisayarda birden** açılır.
  Kontrol edilen PC panoyu sunar. Diğer PC adresi ve anahtarı mevcut (eşleşmiş) bağlantı
  üzerinden alır, ayrıca onay gerekmez.
- Edge varsa uygulama penceresi olarak, yoksa varsayılan tarayıcıda açılır.
- Diğer PC'den gönderilen metin bu PC'nin panosuna (clipboard) da kopyalanır.
  "<ad> panosunu al" karşı PC'nin panosundaki metni akışa ekler.
- Ctrl+V ile resim/dosya yapıştırma ve sürükle-bırak desteklenir. Dosyalar sunan PC'de
  `İndirilenler\LanPano` klasörüne kaydedilir.
- Telefon da sunan PC'deki QR kodu okutarak katılabilir.
- Port 8765; doluysa sonraki boş port (8766–8774) kullanılır. Güvenlik duvarı kuralı
  programa bağlı olduğu için ek izin gerekmez.

## Mimari

- UDP 7071: her uygulama saniyede bir, her ağ kartından yayın yapar; yayınlara unicast cevap verir.
- TCP 7070: Hello + eşleşme anahtarı, girdi olayları, ping/pong (RTT + saat ofseti),
  NACK (kayıp paket listesi), saniyelik rapor (kayıp, kuyruk gecikmesi), host istatistikleri.
- UDP 7070: H.264 paketleri (1400 B). Başlıkta sıra no, kare no, yakalama ve gönderim zamanı.
- Host: DXGI → BGRA→I420 → OpenH264 (camera modu, 16 KB dilim, çok çekirdek) → pacer → UDP.
  Yeni kare beklemeden kodlanır; kareler 5× bitrate hızında zamana yayılarak gönderilir.
- Kayıp kurtarma: client sıra boşluğunu 2 ms sonra NACK'ler (en fazla 4 deneme); host son
  8192 paketi önbellekte tutar. Kareler sırayla çözülür; eksik kare için 40–150 ms beklenir,
  ancak kurtarılamazsa keyframe istenir.
- ABR: yalnızca tıkanıklıkta düşer (kuyruk gecikmesi > 15/40 ms, kurtarılamayan kare,
  ≥300 pakette > %4/%10 kayıp); 3 temiz saniyeden sonra saniyede %10 artar, üst sınır menüdeki kalite.
- Klavye: viewer, düşük seviye klavye hook'unu ayrı bir yardımcı süreçte (`lanremote keyhook`)
  çalıştırır. Windows, öndeki pencerenin kendi sürecindeki hook'u çağırmadığı için bu gerekli.
  Yardımcı, viewer kapanınca kendiliğinden kapanır.
- Oturum boyunca Wi-Fi arka plan taraması kapalı + medya akış modu açık; video akışı QoS
  (WMM video) ile işaretli; 1 ms zamanlayıcı çözünürlüğü.

## Ölçümler (aynı PC, 1080p, sürekli hareketli içerik, 40 Mbit/s)

| | Önce | Sonra |
|---|---|---|
| Kodlama süresi | ~20 ms/kare | ~3 ms/kare |
| FPS | 44–47 | 60 |
| Görüntü gecikmesi | 28–38 ms | 12–18 ms |
| %3 yapay kayıpta atlanan kare | sık donma (keyframe döngüsü) | 0 |

Tanılama: `LANREMOTE_PANO_PORT` pano portu; `LANREMOTE_DEBUG_INPUT=<dosya>` tuş akışını (hook → host) dosyaya yazar; `LANREMOTE_DROP_PCT=3` host'ta yapay paket kaybı; `LANREMOTE_HOME` / `LANREMOTE_PORT`
ikinci bir örneği aynı PC'de ayrı ayar ve portla çalıştırır; viewer stdout'a 3 sn'de bir `STATS` yazar.

## Sınırlar (prototip)

- Şifreleme yok; eşleşme anahtarı ağda düz metin gider. Yalnızca güvenilir LAN'da kullan.
- Yalnızca birincil monitör. İmleç görüntüye çizilmez (client'ın kendi imleci görünür).
- Yazılım encoder (CPU). 1440p/4K veya 120 fps için donanım encoder (NVENC/QSV/AMF) sonraki adım.
- Host yönetici olarak çalışmıyorsa yönetici pencerelerine (UAC) girdi gönderilemez.
- Menü penceresi kapanınca bu PC'ye bağlantı da kapanır (sistem tepsisi yok).
