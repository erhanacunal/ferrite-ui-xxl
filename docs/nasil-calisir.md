# ferrite-ui-xxl nasıl çalışır

> English: [how-it-works.md](how-it-works.md).

Bu doküman cihaz açıldığı andan bir uygulamanın ekrana kare çizdiği ana
kadar olan her şeyi sırayla anlatır: önce ne olur, sonra ne olur, en
sonunda ne olur. Ayrıntılar kaynak kodda ve [plan.md](plan.md)'de, burada
büyük resim var. Adlar iki kartta da (tablet: eTab 4, Exynos 4412; telefon:
Galaxy S4, Exynos 5410) aynıdır, farklar en sondaki tabloda.

![Katmanlar](images/layers.svg)

Kısaca: **Boot ROM → BL1/BL2 → U-Boot (tablet) / SBOOT (telefon) →
uart_boot → ferrite.bin**. Her katman bir sonrakini belleğe yükler,
denetler ve ona atlar; geri dönmez. ferrite.bin bir kez çalışmaya
başladığında bütün cihaz onundur: Linux yok, Android yok, altta başka
bir işletim sistemi yok.

---

## 1. eMMC'de ne nerede

Açılışı anlamak için önce diskte (eMMC) neyin nerede durduğunu bilmek
gerekir:

| Yer | İçinde | Kimin | Değişir mi |
|---|---|---|---|
| eMMC boot bölgesi | BL1, BL2, U-Boot / SBOOT | Samsung'un, imzalı | Hiç dokunulmaz |
| BOOT bölümü (Android'in `boot.img` yeri) | `uart_boot` | Bizim (HAL deposunda) | Bir kez yazılır: fastboot (tablet), Odin / Heimdall (telefon) |
| CACHE (p8, FAT32; yalnız tablet) | `FERRITE/FERRITE.BIN`, `SYSTEM/` WiFi dosyaları | Eski düzen | USERDATA biçimlenene kadar yedek |
| USERDATA (ext4, etiket `ferrite` / `exynos5410`) | `ferrite/ferrite.bin` (+ `ferrite.old`), `system/` (WiFi), `xxl/` (paketler, ayarlar, uygulama dosyaları, framework imajı) | ferrite-ui-xxl | Her `fr firmware`, her kurulumda |

Yani Samsung'un parçaları hiç değişmez; bizim kalıcı parçamız iki
tanedir: BOOT bölümündeki **uart_boot** (nadiren) ve USERDATA'daki
**ferrite.bin** (her yeni sürümde).

---

## 2. İlk olan: Samsung'un zinciri

### ① Boot ROM (iROM)

Güç düğmesine basıldığında PMIC gerilimleri verir ve dört çekirdekten
yalnızca **CPU0** çipin içindeki, değiştirilemeyen ROM'dan çalışmaya
başlar. Diğer üçü bekler. ROM eMMC'nin boot bölgesinden **BL1**'i okur,
imzasını sınar ve çalıştırır.

### ② BL1 + BL2

Samsung'un imzalı ilk aşamaları. Saatleri ve DRAM denetleyicisini kurar
(RAM `0x4000_0000`'dan başlar), güvenli dünyayı (TrustZone) hazırlar ve
asıl önyükleyiciyi DRAM'e yükler. Bundan sonra CPU **Non-secure SVC**
modunda çalışır; ferrite de hep orada kalır.

### ③ U-Boot (tablet) / SBOOT (telefon)

- **Tablet:** kaynağı olmayan, imzalı bir U-Boot (istemi `Willow #`).
  `bootcmd` BOOT bölümünden ≈10 MiB okuyup `0x4000_8000`'e yazar ve
  `bootm` ile bir Linux `zImage`'ı gibi başlatır. Android başlığı
  yüzünden atlama aslında bir sayfa ileriden, `0x4000_9000`'den olur.
- **Telefon:** Samsung'un **SBOOT**'u. O da BOOT bölümündeki "çekirdeği"
  `0x4000_8000`'de başlatır. İndirme modu (Odin) SBOOT'undur, BOOT'ta ne
  olursa olsun hep oradadır: telefon her zaman kurtarılabilir. Telefon
  kapalıyken şarj aleti takılırsa SBOOT yine uart_boot'u başlatır
  (`androidboot.mode=charger`), o da şarj ekranını gösterir.

Bu önyükleyiciler UART'ın saatini ve pinlerini, paneli (ekran açık
kalır), SMP bitini kurulu bırakır; MMU ve önbellekler kapalıdır. `r0`–`r2`
yazmaçlarında Linux'a verdikleri değerler vardır, ferrite bunları da
aktarır.

Bu yüzden her imajımız (uart_boot da ferrite.bin de) bir **zImage
başlığıyla** başlar (`startup.s`: 8 × `mov r0, r0`, `b`, sihirli sayı
`0x016f2818`). Önyükleyicinin tanıdığı tek biçim budur.

---

## 3. Sonra olan: uart_boot

`uart_boot` Linux'un yerine BOOT bölümünde duran küçük bir yükleyicidir
(`vendor/exynos_4412_rs/uart_boot`, `vendor/exynos_5410_rs/uart_boot`).
Amacı: yeni bir yazılım için hiçbir zaman fastboot / Odin gerekmesin, ve
bozuk bir yazılım cihazı asla kilitlemesin.

Açılışta sırasıyla:

1. **Yalnız UART** (tablet 3 s, telefon 2 s): MMU kapalı, konsolu dinler.
   Bu sırada `uartboot.py` bir imaj gönderebilir (`EXYNBOOT`: RAM'den
   çalıştır, `EXYNSAVE`: kaydet ve çalıştır, ...).
2. **WiFi:** `system/wifi.txt` ve çipin yazılımı varsa ağa bağlanır,
   DHCP'den adres alır ve HTTP'de dinler (`POST /boot`, `/save`,
   `/stay`, ...). Adres geldikten sonra 5 s bekler.
3. **Kaydedilmiş uygulama:** kimse bir şey göndermediyse USERDATA'dan
   `ferrite/ferrite.bin`'i okur (tablette USERDATA ext4 değilse
   CACHE'teki `FERRITE/FERRITE.BIN`), dosyanın başındaki CRC-32 ile
   sınar.
4. **Atlama:** imajı `0x5000_0000`'a (sahne alanı) koyar, WiFi çipini
   kapatır, kesmeleri maskeler, MMU'yu ve önbellekleri kapatır,
   önyükleyicinin `r0`–`r2`'siyle oraya atlar.

Kurallar:

- Dosya yoksa ya da CRC tutmazsa beklemeye devam eder. Bozuk bir
  ferrite.bin en fazla bir yeniden başlatmaya mal olur.
- Açılışta **ses kısma** tuşu basılıysa, ya da "test modu" açıksa
  (`ferrite/stay`), kaydedilmiş uygulama başlamaz.
- Konsolda `r` yeniden başlatır, `f` (tablet) fastboot'a, `d` (telefon)
  indirme moduna geçer.

Geliştirme döngüsü de buna dayanır: çalışan ferrite'a `POST
/api/restart`, cihaz uart_boot'a döner, `exynos4412.ps1 http` yeni imajı
`POST /boot` ile 0.4 saniyede RAM'e gönderir. Kalıcı olsun istenirse
`fr firmware --host ...` imajı `PUT /api/firmware` ile doğrudan
ferrite'a verir; ferrite onu `ferrite/ferrite.bin` olarak yazar (eskisi
`ferrite.old` olur) ve bir sonraki açılışta uart_boot onu başlatır.

---

## 4. Sonra olan: ferrite.bin açılıyor (çekirdek)

ferrite.bin, `bsp/exynos4412` (ya da `bsp/exynos5410`) firmware'idir:
HAL + `bsp/common` + VM + gfx + text + ağ, ve içine gömülü olarak
kullanıcı modu çalışma zamanı (`user/rt`), framework (`lib/*.fr`) ve
sistem uygulamaları (durum çubuğu, başlatıcı, Settings, ...).

### 4.1 `_start` (HAL'ın `startup.s`)

- `r0`–`r2`'yi saklar, (A15'te) HYP modundan çıkar, kesmeleri maskeler.
- Yalnız CPU0 devam eder.
- MMU ve önbellekleri kapatır, imaj nereden başlatıldıysa (`0x4000_9000`
  ya da `0x5000_0000`) kendini **bağlandığı adrese, `0x4000_8000`'e
  taşır**. Bu adım zorunludur: kod konumdan bağımsız değildir.
- Her mod için yığın, `.bss` sıfırlanır, VFP/NEON açılır, `main`.

### 4.2 `main` (CPU0), sırasıyla

`bsp/exynos4412/src/main.rs` adım adım şunları yapar:

| # | Ne | Neden |
|---|---|---|
| 1 | Konsola sürüm satırı (`ferrite-xxl 2026.12.06.1, image app ...`) | Hangi sürümün açıldığı belli olsun |
| 2 | MCT zamanlayıcısı başlar, **MMU** açılır, **L2** açılır | Bundan önce kilit ve bellek ayırma yasak |
| 3 | **Heap** (`heap::init`) | `say!`, `Vec`, `Arc` artık serbest |
| 4 | PMIC'in I²C'si; istenirse CPU saati (`FERRITE_MHZ`) | Gerilim / frekans |
| 5 | Duvar saati (RTC'den) | `clock.rs` |
| 6 | **Depolama**: USERDATA ext4 bağlanır (etiketi bizimse), `xxl/settings.txt` okunur | Ayarlar, paketler, dosyalar |
| 7 | GIC, örnekleyici, embassy zamanı, kesmeler açılır | Kesme tabanlı görevler |
| 8 | **Ekran** (panel, FIMD, boş bir tampon), **dokunma**, **ses** (sessizlik çalarak) | CPU0'ın aygıtları |
| 9 | **Ağ** CPU3'te başlar (`net::start`): WiFi, TCP/IP, HTTP API | Her şeyden bağımsız çalışır |
| 10 | Açılış uygulaması belirlenir: `xxl/boot.txt`, yoksa imajınki | |
| 11 | **CPU1 ve CPU2** başlatılır (`smp::start_cpu` → `process_core`) | Uygulamaların çekirdekleri |
| 12 | **Durum çubuğu**, **başlatıcı**, sonra açılış uygulaması çalıştırılır (`procs::run`) | İlk süreçler |
| 13 | CPU0'ın kendi yürütücüsü: `keys_task`, `buttons::task`, `audio::task`, `display::task`, `touch::task` | Sistem tarafı sonsuza kadar |

`main` geri dönmez: son satır `embassy::run` CPU0'ı görevlerine verir.

### 4.3 Çekirdeklerin iş bölümü

| Çekirdek | Ne yapar |
|---|---|
| **CPU0** | Sistem: ekran ve pencere yöneticisi, GPU oynatıcı, dokunma, düğmeler, konsol tuşları, ses karıştırıcı, pil, saat, ayarlar, bekleme modu |
| **CPU1, CPU2** | Süreçler: her uygulama bunlardan birinde (en boş olanında) bir görevdir ve hep orada kalır |
| **CPU3** | Ağ: WiFi sürücüsü, embassy-net, DNS / SNTP, HTTP API (`fr run`, `fr ps`, `fr firmware`, ...), süreçlerin TCP bağlantıları |

Her çekirdekte bir **embassy** yürütücüsü vardır (async görevler). İki
çekirdek arasında paylaşılan her şey `SpinLock` ya da atomiklerden
geçer.

---

## 5. Sonra olan: bir uygulama süreci doğuyor

`procs::run("com.example.app")` çağrıldığında:

1. **Paket çözülür** (`apps.rs`): kurulu `.frx` (`xxl/packages/`), yoksa
   imajdaki. Gerekli modüller sıralanır: önce framework, sonra
   kütüphaneler, en son uygulama. Manifestteki pencere türü ve izinler
   denetlenir.
2. **En boş çekirdek** (CPU1 ya da CPU2) seçilir, sürece bir pid verilir
   ve o çekirdeğin kanalına iletilir.
3. **Zygote** (`userland::spawn_vm`), Android'deki gibi:
   - İlk kez ise çekirdek **pid 0**'ı yaratır: `user/rt`'nin ELF'ini
     (`RUNTIME`) kullanıcı adres alanına (`0x2000_0000`–`0x4000_0000`)
     yükler. Çalışma zamanı framework'ü bağlar (USERDATA'daki
     `xxl/framework.img` imajından hızlıca, yoksa baştan) ve `ZYGOTE`
     çağrısında **donar**.
   - Her uygulama süreci bu donmuş zygote'un **kopyasıdır**
     (`Space::fork`): sayfalar paylaşılır, biri yazınca kopyalanır.
     Böylece bir uygulamanın açılışı framework'ü yeniden yüklemez.
4. **Süreç kendi işini yapar** (`user/rt/src/main.rs`):
   - `BOOT` çağrısıyla neyi çalıştıracağını sorar (modüller, ekran boyu,
     yoğunluk),
   - uygulama modüllerini bağlar (`link.rs`: her işlenen yükleme anında
     denetlenir, VM bellek açısından güvenli kalır), varsa yerel
     kütüphaneleri (`lib/*.so`) yükler,
   - `Vm::new` → `vm.start()`: `Program.Main()` çalışır, uygulama
     görünüm ağacını kurar,
   - ve **looper** döngüsüne girer.

Bir süreç bundan sonra çekirdeği yalnızca `svc #0` çağrılarıyla görür:

| Çağrı | Ne için |
|---|---|
| `BOOT` | Ne çalıştırılacak |
| `MAIL` | Posta kutusu: dokunmalar, tuşlar, mesajlar, pencere durumu |
| `SHOW` | Bir kare (görüntü listesi, `ferrite_gfx::wire` sözcükleri) |
| `SLEEP` | Bir sonraki iş zamanına kadar uyu |
| `CALL` | `Ferrite.System` / `Files`: ayarlar, dosyalar, sesler, pano, Binder, ... (`msg` baytları) |
| `CONNECT` / `SEND` / `RECV` | Ağ bağlantıları (HTTPS sürecin içinde, rustls) |
| `THREAD`, `WAIT` / `WAKE`, `SHARE_*`, ... | İş parçacıkları, futex, paylaşılan bellek |

Çekirdek sürece hiç güvenmez: her çağrıyı izinlere göre denetler, gelen
kareyi baştan sona doğrular. Bir süreç hata yaparsa (abort, geçersiz
işaretçi) yalnız o süreç ölür; döngüde takılırsa 2 ms'lik tik onu 5 ms
sonra çekirdekten alır, posta bekleyip 5 s cevap vermezse (ANR) çekirdek
onu bitirir.

---

## 6. En sonunda olan: sürekli çalışma (bir dokunuştan bir kareye)

Açılış bittiğinde sistem bir döngüde yaşar. Bir parmak dokunuşunun
ekranda bir değişikliğe dönüşmesi:

```mermaid
sequenceDiagram
    participant T as Dokunmatik (CPU0)
    participant W as Pencere yöneticisi (CPU0)
    participant P as Süreç (CPU1/2, kullanıcı modu)
    participant D as Ekran görevi (CPU0)
    participant G as GPU / FIMD

    T->>W: mXT kesmesi: parmak (x, y)
    W->>P: hangi pencerenin altında? → posta kutusuna (o pencerenin koordinatlarında)
    P->>P: MAIL → looper → View ağacı (OnTouch, Button, Scroller…)
    P->>P: Looper.PostFrame: animasyonlar ilerler, değişen View'ler yeniden kaydedilir
    P->>D: SHOW: görüntü listesi (değişmeyen düğümler KEEP)
    D->>D: listeyi doğrular, sahneyi kurar (hangi pencere nerede)
    D->>G: listeyi GPU'da (ya da yazılımla) yüzeyin taranmayan tamponuna çal
    G-->>D: yalnız değişen karolar çizildi
    D->>G: FIMD pencerelerini tek seferde güncelle
    G-->>P: vsync kesmesi → VSYNC_US / FRAME_US (sonraki karenin saati)
```

Biraz daha açarsak:

- **Görünümler dildedir.** `View`, `ViewGroup`, düzenler, `TextView`,
  `RecyclerView`, klavye, diyaloglar `lib/*.fr`'de yazılıdır ve VM'de
  çalışır. Her `View`'in VM'de bir **render düğümü** vardır: kendi
  görüntü listesi, kutusu, matrisi, alfası. Bir animasyon yalnız düğümün
  matrisini / alfasını değiştirir, hiçbir şey yeniden kaydedilmez.
- **Kare bir sözcük listesidir.** Süreç `Screen.Show()` dediğinde bütün
  ağaç bir `ferrite_gfx::List`'tir (u32 sözcükler); `wire.rs` onu çekirdeğe
  taşır, değişmeyen düğümleri `KEEP` ile, resimleri bir kez kimlikle.
- **Oynatıcılar.** Liste ya Mali-400 / SGX'te (`bsp/common/gpu.rs`) ya da
  yazılım oynatıcısında (`crates/gfx`) çalınır; ikisi yuvarlama farkına
  kadar aynı pikseli verir. GPU yalnız değişen karoları çizer (`Damage`).
- **Kompozisyon FIMD'nindir.** Her pencerenin (durum çubuğu, öndeki
  uygulama, geçişteki uygulama) kendi iki tamponu vardır; FIMD bunları
  donanım pencereleri olarak üst üste tarar. Ölçeklenen katmanlar
  (son uygulamalar, ölçek geçişi) GPU'da birleştirilir.
- **Saat vsync'tir.** FIMD'nin kare kesmesi hem ekran görevini uyandırır
  hem de süreçlere ortak sayfadan (`Shared`) zamanı verir; animasyonlar
  bu saate göre ilerler.
- **Arkadaki uygulamalar** kare üretmez (kareleri bekletilir), son
  uygulamalar ekranı açıkken hepsi dondurulur.

Ağ da kendi döngüsündedir: CPU3 HTTP API'ye gelen istekleri (`fr run
--host` ile paket kurma ve çalıştırma, `fr ps`, `fr stop`, ekran
görüntüsü `GET /api/screen`, ...) karşılar.

---

## 7. Ve en son: kapanış, yeniden başlatma, hata

| Olay | Ne olur |
|---|---|
| Güç tuşu kısa | Bekleme: kare yok, CPU1–3 `wfe`'de, CPU3 ve WiFi kapalı, GPU kapalı; CPU0 güç tuşunu bekler |
| Güç tuşu 2 s | Kapanma. + ses açma: yeniden başlatma, + ses kısma: fastboot |
| `POST /api/restart`, konsolda Ctrl+X | Ayarlar yazılır, yeniden başlatma → zincir baştan: ROM → ... → uart_boot |
| Bir uygulama hata verir | Yalnız o süreç ölür; öndeki uygulamaya hata diyaloğu (`Input.Notice`) |
| ferrite.bin bozuk | uart_boot CRC'de yakalar ve bekler; yeni imaj HTTP / UART ile gönderilir |
| Ağ yok ve süreç kalmadı | 15 s sonra yeniden başlatma (uart_boot kaydedilmiş uygulamayı açar) |

---

## 8. Bellek haritası (fiziksel / sanal)

| Adres | Ne |
|---|---|
| `0x2000_0000`–`0x4000_0000` | **Kullanıcı penceresi** (sanal): her sürecin kendi sayfaları, kendi ASID'i. Çekirdekte bu aralık hata verir |
| `0x4000_0100` | Önyükleyicinin ATAGS'ı |
| `0x4000_8000` | **ferrite.bin**'in bağlandığı adres (kod, veri) |
| sonrası | Çekirdek heap'i: sürücüler, yüzeyler, sayfa havuzu (16 MiB'lık parçalar halinde süreçlere) |
| `0x5000_0000` | uart_boot'un sahne alanı (yalnız atlamadan önce) |
| RAM sonu (telefon: son MiB) | `pstore`: yeniden başlatmayı aşan birkaç satır |

Çekirdeğin bölümleri yalnız ayrıcalıklı moda açıktır; kullanıcı sayfaları
ya yazılabilir ya çalıştırılabilir, ikisi birden asla (W^X).

---

## 9. Tablet ve telefon farkları

| | Tablet (eTab 4) | Telefon (Galaxy S4) |
|---|---|---|
| Önyükleyici | U-Boot (`Willow #`), fastboot | SBOOT, indirme modu (Odin / Heimdall) |
| uart_boot ilk bekleme | 3 s UART | 2 s UART |
| Yedek depolama | CACHE (FAT32) USERDATA biçimlenene kadar | Yok; USERDATA'yı firmware biçimler (ses açma ile onay) |
| CPU | 4 × A9, 1 GHz | 4 × A15, 1.1 GHz (A7 kümesi kapalı) |
| GPU | Mali-400 MP4 | PowerVR SGX544MP3 (stok mikroçekirdek) |
| Ekran | 1280 × 800, yoğunluk 1 | 1080 × 1920, yoğunluk 3 (uygulamalar 360 × 640 görür) |
| Tuşlar | güç, ses | güç, ses, home / menü / geri |
| Firmware | `bsp/exynos4412`, `.\exynos4412.ps1` | `bsp/exynos5410`, `.\exynos5410.ps1` |

Geri kalan her şey (süreçler, VM, framework, pencere yöneticisi, ağ,
depolama) `bsp/common` ve `crates/` üzerinden ikisinde de aynıdır.

---

## 10. Bilgisayarda: aynı sistem, donanımsız

`fr sim` bu zincirin 4. aşamasından sonrasını PC'de çalıştırır
(`crates/cc/src/sim.rs`): süreçler, pencere yöneticisi, yazılım
oynatıcısı, aynı framework. Kendi saati vardır, aynı girdiler aynı
pikselleri verir; `tests/golden.rs` bunun üzerine kuruludur. Önyükleme
zinciri, MMU, kullanıcı modu ve yerel kütüphaneler yalnızca cihazdadır.
