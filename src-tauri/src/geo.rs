//! Geographic tagging layer: which country each video was filmed in, by its title.
//!
//! This never touches `.image-categorizer.json`. An image's `category` (Low Text / High Text / …)
//! stays exactly as it was; geo lives in its own sidecars so the whole layer can be deleted and
//! re-derived without risking the library's real classification. Three files, one purpose each:
//!
//! * `.image-categorizer-geo.json`       — the derived per-image records (regenerable, never edited)
//! * `.image-categorizer-geo-gazetteer.json` — the ONE hand-editable table that carries all the
//!   judgement: what a title or a name in it means, plus the fiction denylist. Fix a row here, re-derive, and
//!   every image of that video is corrected.
//! * `.image-categorizer-geo-sets.json`  — built country sets (ordered member lists + provenance)
//!
//! **Only titles place an image, never what a model says the picture shows.** Local models make places up: this
//! library had China for an empty game map and Papua New Guinea for a GTA video, and by December 2026 four of five
//! images in the sets had no other ground than that. A title is read off the window by plain OCR. An image without
//! one is in no set, and a title that names no known place goes to the worklist for a person to decide.
//!
//! The whole layer is a pure function of *(titles × gazetteer)*, needs no model and takes a second or two.
//!
//! Two properties are worth knowing before changing anything here:
//!
//! **Location is a property of the video, not the frame.** A video shot in Japan is in Japan for all 368 of its
//! frames.
//!
//! **Variety is measured in videos, not images.** A country with 400 images drawn from two videos
//! cannot produce a useful set: sixteen frames of two drives teaches one road, not a country, which
//! for geoguessing practice is worse than nothing because it trains a false prior. Every count that
//! decides anything here is therefore a count of distinct *sources* (chunk groups), and images-per-
//! country is reported alongside only as context.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const GEO_FILE_NAME: &str = ".image-categorizer-geo.json";
pub const GEO_GAZETTEER_FILE_NAME: &str = ".image-categorizer-geo-gazetteer.json";
pub const GEO_SETS_FILE_NAME: &str = ".image-categorizer-geo-sets.json";
/// Images kicked out of set building by hand — the escape hatch for pictures that carry a real
/// country but are useless as geography (a portrait, a UI screenshot, a rollercoaster). Written by
/// whichever app spots them (super-image-viewer has a context-menu action) and honoured here, so an
/// exclusion survives every rebuild instead of being undone by the next one.
pub const GEO_EXCLUDED_FILE_NAME: &str = ".image-categorizer-geo-excluded.json";

pub const GEO_SCHEMA_VERSION: u32 = 1;
/// Version of the records file. 2: places come from titles.
pub const GEO_RECORDS_VERSION: u32 = 2;

/// Distinct video sources a country needs before a set built from it is genuinely varied. Sets are
/// still built below this — the user explicitly wants thin countries visible and openable — but they
/// are badged `limited` so a two-video "Canada" can never be mistaken for real practice material.
pub const DIVERSITY_FLOOR: usize = 16;
/// Sources above which a country has enough material for several non-overlapping sets.
pub const DEEP_FLOOR: usize = 32;
/// Below this a country is a token: you have seen the place, you cannot practise it.
pub const SEED_CEILING: usize = 3;

pub const DEFAULT_SET_SIZE: usize = 16;

/// How many unplaced titles the coverage view surfaces. The full list stays in the gazetteer
/// file; this is just the top of it, and a few dozen is already more than one sitting's work.
const WORKLIST_LIMIT: usize = 40;

// ---------------------------------------------------------------------------------------------
// Small sidecar files
// ---------------------------------------------------------------------------------------------

/// A sidecar file a person may have edited. `None` when there is no file; an error when there is one and it
/// cannot be read, which must not be taken for "nothing decided yet": the next save would then replace
/// every decision in it. A byte order mark is what Notepad and PowerShell put in front.
pub fn read_sidecar<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
    let read = || match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<T>(text.trim_start_matches('\u{feff}')).map(Some).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    };
    let mut loaded = read();
    for _ in 1..crate::SIDECAR_READ_ATTEMPTS {
        if loaded.is_ok() {
            break;
        }
        std::thread::sleep(crate::SIDECAR_READ_RETRY);
        loaded = read();
    }
    if let Err(error) = &loaded {
        eprintln!("{} cannot be read: {error}", path.display());
    }
    loaded
}

/// Writes a sidecar through a temporary file and a rename, so a reader sees the old file or the new one and
/// never half of either. `unreadable` is what [`read_sidecar`] said about the file these contents came from.
pub fn write_sidecar(path: &Path, contents: &str, unreadable: Option<&String>) -> Result<(), String> {
    static WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    if let Some(error) = unreadable {
        return Err(format!(
            "Nothing was saved: {} exists but cannot be read ({error}). Saving now would replace everything in \
             it. Correct the file, or move it away to start over.",
            path.display()
        ));
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let temporary = PathBuf::from(temporary);
    // Windows refuses the rename while another program holds the file open without sharing deletes.
    let result = std::fs::write(&temporary, contents).and_then(|()| {
        let mut renamed = std::fs::rename(&temporary, path);
        for _ in 1..crate::SIDECAR_READ_ATTEMPTS {
            if renamed.is_ok() {
                break;
            }
            std::thread::sleep(crate::SIDECAR_READ_RETRY);
            renamed = std::fs::rename(&temporary, path);
        }
        renamed
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|error| format!("Failed to save {}: {error}", path.display()))
}

// ---------------------------------------------------------------------------------------------
// Country reference
// ---------------------------------------------------------------------------------------------

// The reference spine. Coverage is a LEFT JOIN of this list against the derived records — without
// it a country with zero images simply would not exist in the output, and "which countries am I
// missing" is the whole point of the coverage view.
//
// Deliberately ~109 entries, not all 195 UN states: padding the board with Nauru and Tuvalu makes it
// permanently red and trains you to ignore it. These are the countries that realistically turn up in
// street-level / drone / driving footage.
//
// Clusters are confusion neighbourhoods, not continents. Grouping this way is what makes the view
// actionable for km-distance play: "Baltics 0/5" tells you where distance points are being lost in a
// way that an alphabetical list of 109 rows never will.
/// The English names of the countries this app knows.
pub fn country_names() -> impl Iterator<Item = &'static str> {
    COUNTRIES.iter().map(|(name, _, _)| *name)
}

const COUNTRIES: &[(&str, &str, &str)] = &[
    // (name, iso2, cluster)
    ("Finland", "FI", "Nordics"),
    ("Sweden", "SE", "Nordics"),
    ("Norway", "NO", "Nordics"),
    ("Denmark", "DK", "Nordics"),
    ("Iceland", "IS", "Nordics"),
    ("Estonia", "EE", "Baltics & Poland"),
    ("Latvia", "LV", "Baltics & Poland"),
    ("Lithuania", "LT", "Baltics & Poland"),
    ("Poland", "PL", "Baltics & Poland"),
    ("Belarus", "BY", "Baltics & Poland"),
    ("Croatia", "HR", "Balkans"),
    ("Serbia", "RS", "Balkans"),
    ("Bosnia and Herzegovina", "BA", "Balkans"),
    ("Montenegro", "ME", "Balkans"),
    ("North Macedonia", "MK", "Balkans"),
    ("Albania", "AL", "Balkans"),
    ("Slovenia", "SI", "Balkans"),
    ("Bulgaria", "BG", "Balkans"),
    ("Romania", "RO", "Balkans"),
    ("Greece", "GR", "Balkans"),
    ("France", "FR", "Western Europe"),
    ("Germany", "DE", "Western Europe"),
    ("Netherlands", "NL", "Western Europe"),
    ("Belgium", "BE", "Western Europe"),
    ("Austria", "AT", "Western Europe"),
    ("Switzerland", "CH", "Western Europe"),
    ("Ireland", "IE", "Western Europe"),
    ("United Kingdom", "GB", "Western Europe"),
    ("Luxembourg", "LU", "Western Europe"),
    ("Spain", "ES", "Iberia & Italy"),
    ("Portugal", "PT", "Iberia & Italy"),
    ("Italy", "IT", "Iberia & Italy"),
    ("Andorra", "AD", "Iberia & Italy"),
    ("Malta", "MT", "Iberia & Italy"),
    ("Ukraine", "UA", "Eastern Europe"),
    ("Russia", "RU", "Eastern Europe"),
    ("Czechia", "CZ", "Eastern Europe"),
    ("Georgia", "GE", "Eastern Europe"),
    ("Slovakia", "SK", "Eastern Europe"),
    ("Hungary", "HU", "Eastern Europe"),
    ("Moldova", "MD", "Eastern Europe"),
    ("Thailand", "TH", "Southeast Asia"),
    ("Malaysia", "MY", "Southeast Asia"),
    ("Indonesia", "ID", "Southeast Asia"),
    ("Philippines", "PH", "Southeast Asia"),
    ("Vietnam", "VN", "Southeast Asia"),
    ("Cambodia", "KH", "Southeast Asia"),
    ("Laos", "LA", "Southeast Asia"),
    ("Myanmar", "MM", "Southeast Asia"),
    ("Singapore", "SG", "Southeast Asia"),
    ("Japan", "JP", "East Asia"),
    ("South Korea", "KR", "East Asia"),
    ("China", "CN", "East Asia"),
    ("Taiwan", "TW", "East Asia"),
    ("Hong Kong", "HK", "East Asia"),
    ("Mongolia", "MN", "East Asia"),
    ("India", "IN", "South Asia"),
    ("Pakistan", "PK", "South Asia"),
    ("Bangladesh", "BD", "South Asia"),
    ("Sri Lanka", "LK", "South Asia"),
    ("Nepal", "NP", "South Asia"),
    ("Bhutan", "BT", "South Asia"),
    ("Brazil", "BR", "Latin America"),
    ("Argentina", "AR", "Latin America"),
    ("Chile", "CL", "Latin America"),
    ("Peru", "PE", "Latin America"),
    ("Colombia", "CO", "Latin America"),
    ("Bolivia", "BO", "Latin America"),
    ("Ecuador", "EC", "Latin America"),
    ("Uruguay", "UY", "Latin America"),
    ("Paraguay", "PY", "Latin America"),
    ("Mexico", "MX", "Latin America"),
    ("Guatemala", "GT", "Latin America"),
    ("Costa Rica", "CR", "Latin America"),
    ("Panama", "PA", "Latin America"),
    ("South Africa", "ZA", "Africa"),
    ("Kenya", "KE", "Africa"),
    ("Nigeria", "NG", "Africa"),
    ("Ghana", "GH", "Africa"),
    ("Tanzania", "TZ", "Africa"),
    ("Uganda", "UG", "Africa"),
    ("Senegal", "SN", "Africa"),
    ("DR Congo", "CD", "Africa"),
    ("Liberia", "LR", "Africa"),
    ("Ethiopia", "ET", "Africa"),
    ("Botswana", "BW", "Africa"),
    ("Namibia", "NA", "Africa"),
    ("Rwanda", "RW", "Africa"),
    ("Zambia", "ZM", "Africa"),
    ("Zimbabwe", "ZW", "Africa"),
    ("Mozambique", "MZ", "Africa"),
    ("Turkey", "TR", "Middle East & North Africa"),
    ("Egypt", "EG", "Middle East & North Africa"),
    ("Morocco", "MA", "Middle East & North Africa"),
    ("Tunisia", "TN", "Middle East & North Africa"),
    ("Israel", "IL", "Middle East & North Africa"),
    ("Jordan", "JO", "Middle East & North Africa"),
    ("UAE", "AE", "Middle East & North Africa"),
    ("Saudi Arabia", "SA", "Middle East & North Africa"),
    ("Oman", "OM", "Middle East & North Africa"),
    ("Qatar", "QA", "Middle East & North Africa"),
    ("Kuwait", "KW", "Middle East & North Africa"),
    ("Bahrain", "BH", "Middle East & North Africa"),
    ("Iran", "IR", "Middle East & North Africa"),
    ("Iraq", "IQ", "Middle East & North Africa"),
    ("Lebanon", "LB", "Middle East & North Africa"),
    ("Australia", "AU", "Oceania & North America"),
    ("New Zealand", "NZ", "Oceania & North America"),
    ("United States", "US", "Oceania & North America"),
    ("Canada", "CA", "Oceania & North America"),
];

// Cluster display order — the coverage view reads top-down, so the clusters the user actually plays
// most come first rather than falling out in country order.
const CLUSTER_ORDER: &[&str] = &[
    "Nordics",
    "Baltics & Poland",
    "Balkans",
    "Western Europe",
    "Iberia & Italy",
    "Eastern Europe",
    "Southeast Asia",
    "East Asia",
    "South Asia",
    "Latin America",
    "Africa",
    "Middle East & North Africa",
    "Oceania & North America",
];

/// Other ways of writing a country, and countries that are not in the reference list above; the coverage view
/// shows those apart.
const COUNTRY_FORMS: &[(&str, &str)] = &[
    ("usa", "United States"),
    ("u s a", "United States"),
    ("united states of america", "United States"),
    ("america", "United States"),
    ("uk", "United Kingdom"),
    ("great britain", "United Kingdom"),
    ("britain", "United Kingdom"),
    ("england", "United Kingdom"),
    ("english countryside", "United Kingdom"),
    ("scotland", "United Kingdom"),
    ("scottish highlands", "United Kingdom"),
    ("wales", "United Kingdom"),
    ("northern ireland", "United Kingdom"),
    ("korea", "South Korea"),
    ("republic of korea", "South Korea"),
    ("korean coast", "South Korea"),
    ("korean island", "South Korea"),
    ("drc", "DR Congo"),
    ("dr congo", "DR Congo"),
    ("democratic republic of the congo", "DR Congo"),
    ("democratic republic of congo", "DR Congo"),
    ("congo", "DR Congo"),
    ("uae", "UAE"),
    ("united arab emirates", "UAE"),
    ("czech republic", "Czechia"),
    ("turkiye", "Turkey"),
    ("holland", "Netherlands"),
    ("the netherlands", "Netherlands"),
    ("bosnia", "Bosnia and Herzegovina"),
    ("herzegovina", "Bosnia and Herzegovina"),
    ("bih", "Bosnia and Herzegovina"),
    ("macedonia", "North Macedonia"),
    ("burma", "Myanmar"),
    ("swiss alps", "Switzerland"),
    ("swiss alpine", "Switzerland"),
    ("indian railways", "India"),
    ("inner mongolia", "China"),
    ("new south wales", "Australia"),
    ("new england", "United States"),
    ("north korea", "North Korea"),
    ("dprk", "North Korea"),
    ("cabo verde", "Cape Verde"),
    ("virgin islands", "US Virgin Islands"),
    ("cote d ivoire", "Ivory Coast"),
    ("swaziland", "Eswatini"),
    ("macao", "Macau"),
    ("palestine", "Palestine"),
    ("afghanistan", "Afghanistan"),
    ("algeria", "Algeria"),
    ("angola", "Angola"),
    ("armenia", "Armenia"),
    ("azerbaijan", "Azerbaijan"),
    ("bahamas", "Bahamas"),
    ("barbados", "Barbados"),
    ("belize", "Belize"),
    ("benin", "Benin"),
    ("brunei", "Brunei"),
    ("burkina faso", "Burkina Faso"),
    ("burundi", "Burundi"),
    ("cameroon", "Cameroon"),
    ("cape verde", "Cape Verde"),
    ("central african republic", "Central African Republic"),
    ("cuba", "Cuba"),
    ("cyprus", "Cyprus"),
    ("djibouti", "Djibouti"),
    ("dominican republic", "Dominican Republic"),
    ("east timor", "East Timor"),
    ("el salvador", "El Salvador"),
    ("equatorial guinea", "Equatorial Guinea"),
    ("eritrea", "Eritrea"),
    ("eswatini", "Eswatini"),
    ("faroe islands", "Faroe Islands"),
    ("fiji", "Fiji"),
    ("gabon", "Gabon"),
    ("gambia", "Gambia"),
    ("gibraltar", "Gibraltar"),
    ("greenland", "Greenland"),
    ("grenada", "Grenada"),
    ("guinea bissau", "Guinea-Bissau"),
    ("guyana", "Guyana"),
    ("haiti", "Haiti"),
    ("honduras", "Honduras"),
    ("ivory coast", "Ivory Coast"),
    ("jamaica", "Jamaica"),
    ("kazakhstan", "Kazakhstan"),
    ("kosovo", "Kosovo"),
    ("kyrgyzstan", "Kyrgyzstan"),
    ("lesotho", "Lesotho"),
    ("libya", "Libya"),
    ("liechtenstein", "Liechtenstein"),
    ("macau", "Macau"),
    ("madagascar", "Madagascar"),
    ("malawi", "Malawi"),
    ("maldives", "Maldives"),
    ("mauritania", "Mauritania"),
    ("mauritius", "Mauritius"),
    ("monaco", "Monaco"),
    ("nicaragua", "Nicaragua"),
    ("papua new guinea", "Papua New Guinea"),
    ("puerto rico", "Puerto Rico"),
    ("samoa", "Samoa"),
    ("san marino", "San Marino"),
    ("seychelles", "Seychelles"),
    ("sierra leone", "Sierra Leone"),
    ("somalia", "Somalia"),
    ("south sudan", "South Sudan"),
    ("sudan", "Sudan"),
    ("suriname", "Suriname"),
    ("syria", "Syria"),
    ("tajikistan", "Tajikistan"),
    ("togo", "Togo"),
    ("trinidad", "Trinidad and Tobago"),
    ("turkmenistan", "Turkmenistan"),
    ("uzbekistan", "Uzbekistan"),
    ("vanuatu", "Vanuatu"),
    ("venezuela", "Venezuela"),
    ("yemen", "Yemen"),
];

/// Cities, regions, roads and railways that lie in one country, a line for each. Extend freely: an entry places
/// every video whose title mentions it. Left out on purpose are names a title uses for something else (Nice, Split,
/// Cork, Java, Amazon, Hollywood, Silicon Valley, Washington, Salvador): their country is usually named as well.
const PLACES: &[(&str, &[&str])] = &[
    ("Finland", &["helsinki", "tampere", "turku", "lapland", "espoo", "vantaa", "oulu", "rovaniemi", "jyvaskyla", "kuopio", "lahti", "porvoo", "riihimaki", "riihimaella", "pieksamaki"]),
    ("Sweden", &["stockholm", "gothenburg", "malmo", "sundsvall", "gavle", "rattvik", "stromstad", "uppsala", "kiruna"]),
    ("Norway", &["oslo", "bergen", "lofoten", "tromso", "stavanger", "trondheim", "alesund", "svalbard", "hammerfest", "geiranger"]),
    ("Denmark", &["copenhagen", "aarhus", "odense", "aalborg"]),
    ("Iceland", &["reykjavik", "akureyri"]),
    ("Estonia", &["tallinn", "narva", "tartu", "parnu", "saaremaa"]),
    ("Latvia", &["riga", "jurmala", "daugavpils"]),
    ("Lithuania", &["vilnius", "kaunas", "klaipeda", "siauliai", "panevezys", "jonava", "jurbarkas"]),
    ("Poland", &["warsaw", "warszawa", "krakow", "gdansk", "wroclaw", "poznan", "lodz", "zakopane", "katowice", "pultusk", "masuria"]),
    ("Belarus", &["minsk"]),
    ("Croatia", &["zagreb", "dubrovnik", "zadar", "rijeka", "istria"]),
    ("Serbia", &["belgrade", "belgrad", "beograd", "novi sad", "subotica", "vojvodina", "petrovaradin", "sremska mitrovica", "cacak"]),
    ("Bosnia and Herzegovina", &["sarajevo", "mostar", "capljina"]),
    ("Montenegro", &["podgorica", "kotor", "niksic"]),
    ("North Macedonia", &["skopje", "ohrid"]),
    ("Albania", &["tirana", "saranda", "vlora"]),
    ("Slovenia", &["ljubljana", "maribor", "lake bled"]),
    ("Bulgaria", &["sofia", "plovdiv", "varna", "burgas", "pleven", "nikopol", "shipka", "dospat", "bansko", "balkan mountains"]),
    ("Romania", &["bucharest", "transylvania", "transfagarasan", "brasov", "cluj", "timisoara", "sibiu"]),
    ("Greece", &["athens", "santorini", "crete", "thessaloniki", "corfu", "chania", "rhodes", "mykonos", "kefalonia", "heraklion", "meteora"]),
    ("France", &["paris", "marseille", "lyon", "bordeaux", "normandy", "brittany", "corsica", "strasbourg", "toulouse", "nantes", "lille", "provence", "french riviera", "french alps", "annecy", "chamonix", "cannes", "mont blanc"]),
    ("Germany", &["berlin", "munich", "hamburg", "cologne", "frankfurt", "bavaria", "black forest", "stuttgart", "dresden", "leipzig", "dusseldorf", "bremen", "heidelberg", "dortmund", "nuremberg", "hannover", "kiel canal", "nurburgring", "nordstrandischmoor", "autobahn"]),
    ("Netherlands", &["amsterdam", "rotterdam", "utrecht", "the hague", "giethoorn", "keukenhof", "maastricht", "western scheldt"]),
    ("Belgium", &["brussels", "antwerp", "bruges", "ghent"]),
    ("Austria", &["vienna", "salzburg", "innsbruck", "tyrol", "linz", "linzer lokalbahn", "peurbach", "graz", "hallstatt"]),
    ("Switzerland", &["zurich", "geneva", "bern", "lucerne", "interlaken", "zermatt", "basel", "lausanne", "locarno", "lugano", "gotthard", "grindelwald", "lauterbrunnen", "jungfrau", "brienz", "bernina", "chur", "davos", "st moritz", "meiringen"]),
    ("Ireland", &["dublin", "galway", "limerick", "wild atlantic way"]),
    ("United Kingdom", &["london", "manchester", "liverpool", "birmingham", "glasgow", "edinburgh", "cardiff", "belfast", "yorkshire", "cotswolds", "lake district", "cornwall", "snowdonia", "gordale scar", "isle of skye", "fort william", "ullapool", "nc500", "inverness", "aberdeen", "peak district", "isle of man", "mersea island", "buxton", "bakewell", "matlock bath"]),
    ("Spain", &["madrid", "barcelona", "valencia", "seville", "andalusia", "mallorca", "menorca", "ibiza", "soller", "canary islands", "gran canaria", "lanzarote", "fuerteventura", "tenerife", "malaga", "bilbao", "zaragoza", "torrevieja", "alicante", "benidorm"]),
    ("Portugal", &["lisbon", "lissabon", "porto", "madeira", "algarve", "alfama", "azores", "coimbra", "sintra"]),
    ("Italy", &["rome", "milan", "naples", "venice", "florence", "turin", "sicily", "sardinia", "tuscany", "dolomites", "amalfi", "portofino", "positano", "catania", "bologna", "genoa", "palermo", "verona", "trieste", "lake como", "lake garda", "cinque terre", "bergamo", "calabria", "puglia"]),
    ("Malta", &["valletta"]),
    ("Ukraine", &["kyiv", "kiev", "lviv", "odesa", "odessa", "kharkiv"]),
    ("Russia", &["moscow", "saint petersburg", "st petersburg", "st peterburg", "siberia", "vladivostok", "kamchatka", "yelizovo", "vyborg", "kaliningrad", "murmansk", "sochi", "norilsk"]),
    ("Czechia", &["prague", "praha", "brno", "ostrava", "karlovy vary", "cesky krumlov", "plzen"]),
    ("Slovakia", &["bratislava", "kosice"]),
    ("Hungary", &["budapest", "balaton", "szeged", "debrecen"]),
    ("Moldova", &["chisinau"]),
    ("Georgia", &["tbilisi", "batumi", "kutaisi"]),
    ("Armenia", &["yerevan"]),
    ("Azerbaijan", &["baku"]),
    ("Kazakhstan", &["almaty", "astana"]),
    ("Uzbekistan", &["tashkent", "samarkand", "bukhara"]),
    ("Thailand", &["bangkok", "phuket", "chiang mai", "pattaya", "krabi", "koh samui", "lumpini park"]),
    ("Malaysia", &["kuala lumpur", "penang", "borneo", "johor", "sabah", "sarawak", "langkawi"]),
    ("Indonesia", &["jakarta", "bali", "sumatra", "surabaya", "yogyakarta", "bandung", "surakarta", "krakatau", "lombok", "sulawesi"]),
    ("Philippines", &["manila", "cebu", "davao", "gensan", "general santos", "luzon", "mindanao", "visayas", "samar", "leyte", "dumaguete", "bacolod", "quezon city", "valenzuela city", "eastwood city", "cavite", "baguio", "tagaytay", "palawan", "boracay", "mandaue", "liloan", "iloilo", "makati", "binondo", "surigao", "bukidnon", "calax", "tplex", "nlex", "slex", "ph loop"]),
    ("Vietnam", &["hanoi", "ho chi minh", "saigon", "da nang", "ha giang", "ha long"]),
    ("Cambodia", &["phnom penh", "angkor", "siem reap"]),
    ("Laos", &["vientiane", "luang prabang"]),
    ("Myanmar", &["yangon", "mandalay", "bagan", "pazundaung", "pansodan", "danyingon"]),
    ("Japan", &["tokyo", "tokio", "osaka", "kyoto", "nagoya", "sapporo", "fukuoka", "hokkaido", "okinawa", "honshu", "kyushu", "shikoku", "aichi", "shizuoka", "hiroshima", "yokohama", "kobe", "nara", "kochi", "sendai", "nagasaki", "kanazawa", "nikko", "hakone", "beppu", "oita", "kagoshima", "matsuyama", "ehime", "miyajima", "japanese alps", "mount fuji", "mt fuji", "shibuya", "shinjuku", "nakano", "ginza", "akihabara", "asakusa", "onsen"]),
    ("South Korea", &["seoul", "busan", "jeju", "incheon", "gangnam", "gangwon", "daegu", "gyeongju", "sokcho", "gyeongin", "yongmeori", "hongdae", "myeongdong", "itaewon"]),
    ("North Korea", &["pyongyang", "pyongui"]),
    ("China", &["beijing", "shanghai", "shenzhen", "guangzhou", "chengdu", "chongqing", "xian", "tibet", "yunnan", "hangzhou", "xinjiang", "hubei", "sichuan", "guizhou", "wuhan", "nanjing", "suzhou", "zhangjiajie", "guilin", "harbin", "great wall"]),
    ("Taiwan", &["taipei", "kaohsiung", "taichung"]),
    ("Hong Kong", &["kowloon"]),
    ("Mongolia", &["ulaanbaatar"]),
    ("India", &["mumbai", "delhi", "bangalore", "bengaluru", "kolkata", "chennai", "hyderabad", "jaipur", "kerala", "goa", "varanasi", "uttar pradesh", "paharganj", "rajasthan", "tamil nadu", "telangana", "pune", "agra", "ladakh"]),
    ("Pakistan", &["karachi", "lahore", "islamabad", "rawalpindi", "peshawar", "karakoram", "hunza", "skardu", "gilgit", "kohala"]),
    ("Bangladesh", &["dhaka"]),
    ("Sri Lanka", &["colombo"]),
    ("Nepal", &["kathmandu", "himalayas", "pokhara"]),
    ("Bhutan", &["thimphu"]),
    ("Brazil", &["sao paulo", "rio de janeiro", "brasilia", "belo horizonte", "curitiba", "minas gerais", "vitoria minas railway", "corcovado", "copacabana", "carajas", "trem do pampa", "porto alegre", "florianopolis", "recife", "fortaleza", "manaus"]),
    ("Argentina", &["buenos aires", "patagonia", "cordoba", "bariloche", "ushuaia", "mendoza", "uspallata", "ruta 40", "el bolson"]),
    ("Chile", &["santiago", "atacama", "valparaiso", "antofagasta", "iquique", "temuco", "osorno", "puerto montt", "puerto varas", "punta arenas", "algarrobo"]),
    ("Peru", &["lima", "cusco", "machu picchu", "arequipa", "ancash", "huancayo", "puno", "chimbote", "ayacucho", "ferrocarril central andino", "chosica", "panamericana sur"]),
    ("Colombia", &["bogota", "medellin", "cartagena", "barranquilla"]),
    ("Bolivia", &["la paz", "tupiza", "villazon", "uyuni", "oruro", "cochabamba"]),
    ("Ecuador", &["quito", "galapagos", "guayaquil"]),
    ("Uruguay", &["montevideo"]),
    ("Paraguay", &["asuncion"]),
    ("Mexico", &["mexico city", "cdmx", "cancun", "guadalajara", "yucatan", "monterrey", "montemorelos", "tamaulipas", "ciudad victoria", "zacatecas", "san luis potosi", "aguascalientes", "jalisco", "queretaro", "puebla", "oaxaca", "mazatlan", "tijuana", "tecamac", "zumpango"]),
    ("Guatemala", &["guatemala city"]),
    ("Honduras", &["san pedro sula", "puerto cortes", "tegucigalpa"]),
    ("El Salvador", &["san salvador"]),
    ("Panama", &["panama city"]),
    ("Cuba", &["havana"]),
    ("Jamaica", &["montego bay"]),
    ("Barbados", &["oistins"]),
    ("Dominican Republic", &["jarabacoa", "santo domingo", "punta cana"]),
    ("US Virgin Islands", &["st croix", "saint croix"]),
    ("South Africa", &["cape town", "johannesburg", "durban", "pretoria", "drakensberg", "lady grey"]),
    ("Lesotho", &["maseru", "qacha s nek"]),
    ("Kenya", &["nairobi", "mombasa"]),
    ("Nigeria", &["lagos", "abuja"]),
    ("Ghana", &["accra", "kumasi"]),
    ("Tanzania", &["dar es salaam", "zanzibar", "kilimanjaro"]),
    ("Uganda", &["kampala"]),
    ("Senegal", &["dakar"]),
    ("DR Congo", &["kinshasa", "matadi"]),
    ("Liberia", &["monrovia"]),
    ("Ethiopia", &["addis ababa"]),
    ("Botswana", &["gaborone", "okavango"]),
    ("Namibia", &["windhoek", "swakopmund"]),
    ("Rwanda", &["kigali"]),
    ("Zambia", &["lusaka"]),
    ("Zimbabwe", &["harare", "bulawayo"]),
    ("Mozambique", &["maputo"]),
    ("Turkey", &["istanbul", "ankara", "izmir", "antalya", "cappadocia", "bosphorus", "sultanahmet", "taksim", "trabzon", "bodrum"]),
    ("Egypt", &["cairo", "alexandria", "giza", "luxor"]),
    ("Morocco", &["marrakech", "casablanca", "fez", "tangier"]),
    ("Tunisia", &["tunis"]),
    ("Israel", &["jerusalem", "tel aviv"]),
    ("Jordan", &["amman", "petra", "wadi rum"]),
    ("UAE", &["dubai", "abu dhabi", "sharjah"]),
    ("Saudi Arabia", &["riyadh", "jeddah", "mecca"]),
    ("Oman", &["muscat", "salalah"]),
    ("Qatar", &["doha"]),
    ("Kuwait", &["kuwait city"]),
    ("Bahrain", &["manama"]),
    ("Iran", &["tehran"]),
    ("Iraq", &["baghdad"]),
    ("Lebanon", &["beirut"]),
    ("Australia", &["sydney", "melbourne", "brisbane", "perth", "fremantle", "adelaide", "canberra", "hobart", "cairns", "tasmania", "queensland", "outback", "great ocean road"]),
    ("New Zealand", &["auckland", "wellington", "queenstown", "christchurch", "rotorua", "dunedin", "wanaka", "glenorchy", "arrowtown", "milford sound", "fiordland", "te anau"]),
    ("Canada", &["toronto", "vancouver", "montreal", "calgary", "ottawa", "quebec", "british columbia", "alberta", "ontario", "banff", "yukon", "whistler", "nova scotia", "newfoundland", "winnipeg", "edmonton", "saskatchewan"]),
    ("United States", &[
        "alabama", "alaska", "arizona", "arkansas", "california", "colorado", "connecticut", "delaware",
        "florida", "hawaii", "idaho", "illinois", "indiana", "iowa", "kansas", "kentucky", "louisiana",
        "maine", "maryland", "massachusetts", "michigan", "minnesota", "mississippi", "missouri",
        "montana", "nebraska", "nevada", "new hampshire", "new jersey", "new mexico", "north carolina",
        "north dakota", "ohio", "oklahoma", "oregon", "pennsylvania", "rhode island", "south carolina",
        "south dakota", "tennessee", "texas", "utah", "vermont", "virginia", "west virginia", "wisconsin",
        "wyoming", "washington dc", "washington state", "north georgia", "blue ridge",
        "new york", "nyc", "manhattan", "brooklyn", "los angeles", "san francisco",
        "chicago", "houston", "phoenix", "philadelphia", "philly", "pittsburgh", "san diego", "dallas", "fort worth",
        "austin", "seattle", "denver", "boston", "baltimore", "atlanta", "miami", "las vegas", "portland", "detroit",
        "cleveland", "cincinnati", "st louis", "minneapolis", "new orleans", "nashville", "salt lake city",
        "san antonio", "sacramento", "kansas city", "times square", "sierra nevada mountains", "grand canyon",
        "yosemite", "yellowstone", "appalachian", "rocky mountains", "skagway", "anchorage", "honolulu",
        "pacific northwest", "key west", "key largo", "lake tahoe", "palm beach", "santa monica", "venice beach",
        "six flags", "route 66", "griffith park", "griffith observatory", "zion canyon", "zion national park",
    ]),
];

/// Countries whose name is as often a person, a US state or an ordinary word. One counts only when the title says it
/// shows a place and names no other: "Atlanta, Georgia" is the United States, "Mali Beograd" is a village in
/// Serbia, "Jordan Peterson" is nowhere.
const ALSO_ORDINARY_WORDS: &[&str] = &["georgia", "jordan", "chad", "mali", "niger", "guinea", "turkey"];

/// Phrases that hold a place's name and mean something else.
const NOT_PLACES: &[&str] = &[
    "north america", "south america", "central america", "latin america",
    "goa trance", "goa spirit", "goa set", "retro goa", "acid goa", "oldschool goa", "old school goa",
    "paris fashion week", "paris hilton", "north georgia", "ho chi minh trail",
];

/// Words of a title that says it shows a place.
const TRIP_WORDS: &[&str] = &[
    "driving", "drive", "driver", "drivers", "walk", "walking", "tour", "ride", "riding", "cab", "train", "trains", "tram", "metro", "subway",
    "railway", "railways", "scenic", "trip", "travel", "aerial", "pov", "timelapse", "shipspotting", "hike", "hiking",
    "cycling", "exploring", "explore", "4k", "8k", "hdr", "conduciendo", "carretera", "carreteras", "ruta", "webcam",
];

/// Words that make a title worth a line in the worklist when no country was found in it, besides those above.
const PLACE_WORDS: &[&str] = &[
    "road", "roads", "highway", "motorway", "expressway", "route", "street", "streets", "city", "town", "village", "beach", "island",
    "coast", "coastal", "countryside", "mountain", "mountains", "river", "lake", "canal", "port", "bridge", "temple", "castle", "trail",
];

/// Words of a title about a country instead: what such a video shows is maps, studios, and footage from anywhere.
const NEWS_WORDS: &[&str] = &[
    "war", "wars", "warfare", "army", "military", "troops", "soldiers", "frontline", "battlefield", "combat", "missile", "missiles",
    "attack", "attacks", "attacking", "strikes", "strike", "offensive", "invasion", "mobilization", "refinery", "refineries",
    "sanctions", "nato", "putin", "trump", "kremlin", "nuclear", "economy", "supermajority",
];

/// In this library their names are news unless the title says that it shows a place.
const IN_THE_NEWS: &[&str] = &["Russia", "Ukraine"];

/// Words of a title that goes from one country to another. Without one, two countries in a title are being compared.
const ROUTE_WORDS: &[&str] = &["to", "through", "across", "between", "via", "border", "hasta", "hacia"];

/// A flight from one country to another shows a cabin and both ends, and nobody can tell which picture is which.
const FLIGHT_WORDS: &[&str] = &["flight", "airbus", "boeing", "tripreport", "airways", "airlines"];

/// What the title bar reads when it shows several browser tabs or another program's menu, and not one title.
const NOT_ONE_TITLE: &[&str] = &["http", "localhost", "chatgpt com", "history context", "file edit selection", "new tab", "youtube"];

/// Default title patterns marking a whole video as game footage, which can name a real country ("AC Japan").
/// Extend via the gazetteer file, not here.
const DEFAULT_FICTION_TITLE_PATTERNS: &[&str] = &[
    "exploring empty bf",
    "exploring bf",
    "exploring empty halo",
    "exploring halo",
    "halo 2",
    "halo 3",
    "halo infinite",
    "beamng",
    "gta v",
    "gta 5",
    "cyberpunk 2077",
    "microsoft flight simulator",
    "euro truck simulator",
    "american truck simulator",
    "assetto corsa",
    "forza horizon",
    "minecraft",
    "snowrunner",
    "farming simulator",
    "arma 3",
    "battlefield 1",
    "battlefield 3",
    "battlefield 4",
    "battlefield v",
    "dlss",
    "gameplay",
];

// ---------------------------------------------------------------------------------------------
// Gazetteer — the one hand-editable table
// ---------------------------------------------------------------------------------------------

/// The editable decision table. `overrides` wins over every built-in rule, so any single bad call
/// can be corrected by hand without touching code; `unresolved` is regenerated on every derive and
/// is deliberately a *worklist* — titles the resolver could not place, sorted by how many
/// images each would fix. Moving a line from `unresolved` into `overrides` and re-deriving is the
/// intended loop for raising coverage.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Gazetteer {
    #[serde(default = "gazetteer_version")]
    pub version: u32,
    #[serde(default)]
    pub note: String,
    /// A title, or a name inside titles (lowercased) -> country, `"A, B"` for a trip across a border, or `null`:
    /// this is no place. An empty string rejects too.
    #[serde(default)]
    pub overrides: BTreeMap<String, Option<String>>,
    /// Extra group-title substrings that mark a video as fictional, on top of the built-ins.
    #[serde(default)]
    pub fiction_title_patterns: Vec<String>,
    /// Regenerated each derive: titles without a known place and how many images each accounts for.
    #[serde(default)]
    pub unresolved: BTreeMap<String, u32>,
    /// Why the file on disk could not be read, when it exists and could not. Such a table is empty, and
    /// [`save_gazetteer`] refuses it.
    #[serde(skip)]
    pub unreadable: Option<String>,
}

fn gazetteer_version() -> u32 {
    1
}

impl Default for Gazetteer {
    fn default() -> Self {
        Self {
            version: gazetteer_version(),
            note: GAZETTEER_NOTE.to_string(),
            overrides: BTreeMap::new(),
            fiction_title_patterns: Vec::new(),
            unresolved: BTreeMap::new(),
            unreadable: None,
        }
    }
}

const GAZETTEER_NOTE: &str = "Hand-edit 'overrides' to fix geo tagging: \"name or whole title\": \"Country\" \
places every video whose title holds it, \"Country A, Country B\" is a trip across a border, and null says \
that it is no place. Keys are lowercase. 'unresolved' is regenerated on every derive and lists the titles that \
seem to show a place but name none that is known, with the number of images each would place - work down it from \
the top. 'fictionTitlePatterns' adds video titles (substring match, lowercase) whose frames should be \
excluded as game or fictional footage.";

pub fn gazetteer_path(root: &Path) -> PathBuf {
    root.join(GEO_GAZETTEER_FILE_NAME)
}

pub fn load_gazetteer(root: &Path) -> Gazetteer {
    match read_sidecar(&gazetteer_path(root)) {
        Ok(file) => file.unwrap_or_default(),
        Err(error) => Gazetteer { unreadable: Some(error), ..Gazetteer::default() },
    }
}

pub fn save_gazetteer(root: &Path, gazetteer: &Gazetteer) -> Result<(), String> {
    let json = serde_json::to_string_pretty(gazetteer)
        .map_err(|error| format!("Failed to serialize gazetteer: {error}"))?;
    write_sidecar(&gazetteer_path(root), &json, gazetteer.unreadable.as_ref())
}

/// The hand-decision table on its own, for the worklist UI to show what has already been decided.
/// Read straight off disk rather than cached, so decisions made by hand-editing the file show up
/// in the app too — the file stays the single store, exactly as the review panel treats it.
pub fn overrides(root: &Path) -> BTreeMap<String, Option<String>> {
    load_gazetteer(root).overrides
}

/// Record one decision about one title — the same edit `overrides` takes by hand, made
/// from the worklist instead. `action` is `place` (with `country`, or `"A, B"` for a route),
/// `reject` (no place), or `clear` (hand it back to the resolver's own judgement).
///
/// Keys are stored lowercased, matching the hand-edit contract in `GAZETTEER_NOTE`; the resolver
/// runs `normalize()` over both sides at lookup time, so that is all the canonicalization needed.
/// Returns the whole table so a caller can repaint every row from one round trip.
pub fn set_override(
    root: &Path,
    location: &str,
    action: &str,
    country: Option<&str>,
) -> Result<BTreeMap<String, Option<String>>, String> {
    let key = location.trim().to_lowercase();
    if key.is_empty() {
        return Err("No title to decide about.".to_string());
    }

    let mut gazetteer = load_gazetteer(root);
    match action {
        "place" => {
            // Stored in the same shape a hand-editor would write, so re-reading the file and
            // re-saving it from the UI can never rewrite someone's routes into another format.
            let parts: Vec<String> = country
                .unwrap_or("")
                .split(',')
                .map(|part| part.trim().to_string())
                .filter(|part| !part.is_empty())
                .collect();
            if parts.is_empty() {
                return Err("Type a country before saving.".to_string());
            }
            gazetteer.overrides.insert(key, Some(parts.join(", ")));
        }
        "reject" => {
            gazetteer.overrides.insert(key, None);
        }
        "clear" => {
            gazetteer.overrides.remove(&key);
        }
        other => return Err(format!("Unknown override action: {other}")),
    }

    gazetteer.note = GAZETTEER_NOTE.to_string();
    save_gazetteer(root, &gazetteer)?;
    Ok(gazetteer.overrides)
}

/// A cheap stable fingerprint of the hand-edited parts of the gazetteer. Stored on every derived
/// record and every built set, so a set can be spotted as predating a correction rather than
/// silently carrying stale tags.
fn gazetteer_fingerprint(gazetteer: &Gazetteer) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    for (key, value) in &gazetteer.overrides {
        key.hash(&mut hasher);
        value.hash(&mut hasher);
    }
    for pattern in &gazetteer.fiction_title_patterns {
        pattern.hash(&mut hasher);
    }
    hasher.finish()
}

// ---------------------------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------------------------

/// Lowercases and strips punctuation to a comparable form, keeping commas as part separators.
///
/// Lowercases every script, as the worklist and the gazetteer keys do: a decision about "šiauliai" must reach
/// "Šiauliai". Then without the accents, which the tables here do not have: "São Paulo" is "sao paulo".
fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = true;
    for ch in text.chars().flat_map(char::to_lowercase).flat_map(without_accent) {
        let mapped = if ch.is_alphanumeric() {
            ch
        } else if ch == ',' {
            ','
        } else {
            ' '
        };
        if mapped == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(mapped);
    }
    out.trim().trim_end_matches(',').trim().to_string()
}

/// A small letter as it is written without its accent; anything else as it is. An accent that is a character of
/// its own, as in text copied from a Mac or left over when `İ` becomes an `i`, goes.
fn without_accent(letter: char) -> impl Iterator<Item = char> {
    const PLAIN: &[(&str, &str)] = &[
        ("àáâãäåāăąǎạảấầẩẫậắằẳẵặ", "a"),
        ("çćĉċč", "c"),
        ("ďđð", "d"),
        ("èéêëēĕėęěẹẻẽếềểễệ", "e"),
        ("ĝğġģ", "g"),
        ("ĥħ", "h"),
        ("ìíîïĩīĭįıǐỉị", "i"),
        ("ĵ", "j"),
        ("ķ", "k"),
        ("ĺļľŀł", "l"),
        ("ñńņňŉ", "n"),
        ("òóôõöøōŏőơǒọỏốồổỗộớờởỡợ", "o"),
        ("ŕŗř", "r"),
        ("śŝşšș", "s"),
        ("ţťŧț", "t"),
        ("ùúûüũūŭůűųưǔụủứừửữự", "u"),
        ("ŵ", "w"),
        ("ýÿŷỳỵỷỹ", "y"),
        ("źżž", "z"),
        ("æ", "ae"),
        ("œ", "oe"),
        ("ß", "ss"),
        ("þ", "th"),
    ];
    let plain = if letter.is_ascii() { None } else { PLAIN.iter().find(|(letters, _)| letters.contains(letter)).map(|(_, plain)| *plain) };
    let itself = (plain.is_none() && !('\u{300}'..='\u{36f}').contains(&letter)).then_some(letter);
    plain.unwrap_or_default().chars().chain(itself)
}

/// Every place `needle` stands in `haystack` as whole words, as byte ranges. Plain `contains` would find "chad"
/// inside "chadwick" and "mali" inside "malignant".
fn word_spans<'a>(haystack: &'a str, needle: &'a str) -> impl Iterator<Item = (usize, usize)> + 'a {
    let h = haystack.as_bytes();
    haystack.match_indices(needle).map(|(at, found)| (at, at + found.len())).filter(move |(at, after)| {
        after > at
            && (*at == 0 || !h[at - 1].is_ascii_alphanumeric())
            && (*after >= h.len() || !h[*after].is_ascii_alphanumeric())
    })
}

/// What a title says about where its video was filmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitlePlace {
    /// More than one is a trip across a border, and the video belongs to each.
    Countries(Vec<String>),
    /// Decided by hand: this title names no place.
    NotAPlace,
    /// It names a country and is about it, not from it.
    News,
    /// It says it shows a place, and nothing here knows where that is. These become the worklist.
    Unplaced,
    Nothing,
}

/// The lookup tables, made once per derive.
pub struct Resolver {
    countries: Vec<(String, String)>,
    places: Vec<(String, String)>,
    ordinary: Vec<(String, String)>,
    /// Decisions made by hand, about a whole title or a name inside one.
    decided: Vec<(String, Vec<String>)>,
    rejected: Vec<String>,
    fiction_patterns: Vec<String>,
    pub fingerprint: u64,
}

fn has_any(words: &[&str], of: &[&str]) -> bool {
    words.iter().any(|word| of.contains(word))
}

impl Resolver {
    pub fn new(gazetteer: &Gazetteer) -> Self {
        let mut countries: Vec<(String, String)> = Vec::new();
        let mut ordinary: Vec<(String, String)> = Vec::new();
        for (name, iso, _cluster) in COUNTRIES {
            let written = normalize(name);
            // A flag after the name is read as its two letters, and often stuck to it: "Colombiaco".
            countries.push((format!("{written}{}", iso.to_lowercase()), name.to_string()));
            let list = if ALSO_ORDINARY_WORDS.contains(&written.as_str()) { &mut ordinary } else { &mut countries };
            list.push((written, name.to_string()));
        }
        for name in ALSO_ORDINARY_WORDS.iter().filter(|name| !ordinary.iter().any(|(known, _)| known == *name)).collect::<Vec<_>>() {
            let mut letters = name.chars();
            let country = letters.next().map(|first| first.to_uppercase().chain(letters).collect()).unwrap_or_default();
            ordinary.push((name.to_string(), country));
        }
        countries.extend(COUNTRY_FORMS.iter().map(|(form, country)| (form.to_string(), country.to_string())));
        let places = PLACES
            .iter()
            .flat_map(|(country, names)| names.iter().map(|name| (name.to_string(), country.to_string())))
            .collect();

        let mut decided = Vec::new();
        let mut rejected = Vec::new();
        for (key, value) in &gazetteer.overrides {
            let countries: Vec<String> =
                value.iter().flat_map(|raw| raw.split(',')).map(|part| part.trim().to_string()).filter(|part| !part.is_empty()).collect();
            match normalize(key) {
                key if key.is_empty() => {}
                key if countries.is_empty() => rejected.push(key),
                key => decided.push((key, countries)),
            }
        }

        let fiction_patterns = DEFAULT_FICTION_TITLE_PATTERNS
            .iter()
            .map(|pattern| pattern.to_string())
            .chain(gazetteer.fiction_title_patterns.iter().map(|pattern| pattern.trim().to_lowercase()).filter(|pattern| !pattern.is_empty()))
            .collect();

        Self { countries, places, ordinary, decided, rejected, fiction_patterns, fingerprint: gazetteer_fingerprint(gazetteer) }
    }

    /// True when a video title marks it as game or fictional footage.
    pub fn is_fiction_title(&self, title: &str) -> bool {
        let lowered = title.to_lowercase();
        self.fiction_patterns.iter().any(|pattern| lowered.contains(pattern.as_str()))
    }

    /// Where the title says its video was filmed.
    pub fn place(&self, title: &str) -> TitlePlace {
        let title = normalize(title);
        // Hand decisions win outright: that is the point of the file.
        if self.rejected.contains(&title) {
            return TitlePlace::NotAPlace;
        }
        let decided = found_in(&title, self.decided.iter().map(|(name, countries)| (name.as_str(), countries)));
        if !decided.is_empty() {
            let countries: BTreeSet<String> = alone(&decided, &[]).flat_map(|countries| countries.iter().cloned()).collect();
            return TitlePlace::Countries(countries.into_iter().collect());
        }
        if NOT_ONE_TITLE.iter().any(|mark| title.contains(mark)) {
            return TitlePlace::Nothing;
        }

        let words: Vec<&str> = title.split([' ', ',']).filter(|word| !word.is_empty()).collect();
        // "Norway Now" is a webcam.
        let is_trip = has_any(&words, TRIP_WORDS) || (words.len() <= 3 && words.last() == Some(&"now"));
        let countries = found_in(&title, self.countries.iter().map(|(name, country)| (name.as_str(), country)));
        let places = found_in(&title, self.places.iter().map(|(name, country)| (name.as_str(), country)));
        let ordinary = found_in(&title, self.ordinary.iter().map(|(name, country)| (name.as_str(), country)));
        let blocked: Vec<(usize, usize)> = NOT_PLACES
            .iter()
            .copied()
            .chain(self.rejected.iter().map(String::as_str))
            .flat_map(|name| word_spans(&title, name))
            .collect();
        // A name inside a longer one does not count: "North Korea" is not Korea, nor "South America" America.
        let spans: Vec<(usize, usize)> =
            countries.iter().chain(&places).chain(&ordinary).map(|(span, _)| *span).chain(blocked).collect();
        let mut named: BTreeSet<String> = alone(&countries, &spans).cloned().collect();
        let around: BTreeSet<String> = alone(&places, &spans).cloned().collect();
        if is_trip && named.is_empty() && around.is_empty() {
            named.extend(alone(&ordinary, &spans).cloned());
        }
        // Two countries named in full on a trip are its two ends.
        let is_route = has_any(&words, ROUTE_WORDS) || (is_trip && named.len() > 1);
        if named.is_empty() {
            named = around;
        } else {
            // A city says less than a country beside it ("Yadan Grand Canyon, China"), unless the trip starts or ends there.
            let ends = places.iter().filter(|((from, _), _)| ["from ", "to "].iter().any(|word| title[..*from].ends_with(word)));
            named.extend(alone(&ends.copied().collect::<Vec<_>>(), &spans).cloned());
        }

        if named.is_empty() {
            let shows_one = (is_trip || has_any(&words, PLACE_WORDS)) && title_tokens(&title).len() >= TITLE_MIN_TOKENS;
            return if shows_one && !has_any(&words, NEWS_WORDS) { TitlePlace::Unplaced } else { TitlePlace::Nothing };
        }
        let in_the_news = named.iter().all(|country| IN_THE_NEWS.contains(&country.as_str())) || has_any(&words, NEWS_WORDS);
        if (in_the_news && !is_trip) || title.contains("update from ukraine") {
            return TitlePlace::News;
        }
        if named.len() > 1 && (!is_route || has_any(&words, FLIGHT_WORDS)) {
            return TitlePlace::Nothing;
        }
        TitlePlace::Countries(named.into_iter().collect())
    }
}

/// Where each of `names` stands in `title`, and what it stands for.
fn found_in<'a, T>(title: &str, names: impl Iterator<Item = (&'a str, &'a T)>) -> Vec<((usize, usize), &'a T)> {
    names.flat_map(|(name, of)| word_spans(title, name).map(|span| (span, of)).collect::<Vec<_>>()).collect()
}

/// What is left of `found` without the names that stand inside a longer one, of theirs or of `others`.
fn alone<'a, 'b, T>(found: &'b [((usize, usize), &'a T)], others: &'b [(usize, usize)]) -> impl Iterator<Item = &'a T> + 'b {
    found
        .iter()
        .filter(move |((from, to), _)| {
            let inside = |(start, end): &(usize, usize)| *start <= *from && to <= end && end - start > to - from;
            !others.iter().any(inside) && !found.iter().any(|(span, _)| inside(span))
        })
        .map(|(_, of)| *of)
}

// ---------------------------------------------------------------------------------------------
// Source identity — collapsing OCR readings of one video title into one video
// ---------------------------------------------------------------------------------------------

/// Fraction of words two title readings must share — after allowing for OCR mangling — to be
/// judged the same video. High on purpose: two videos from one channel differ by only their place
/// name ("[4K] PARIS Aerial Drone Film" / "[4K] LONDON Aerial Drone Film"), and merging *those*
/// would be far worse than leaving a title split, so the margin has to sit above that case.
const TITLE_MERGE_SIMILARITY: f64 = 0.8;
/// Below this many usable tokens a title is too short to identify anything, so it is never merged.
const TITLE_MIN_TOKENS: usize = 3;
/// A token in more groups than this ("driving", "youtube") tells us nothing and would only make the
/// candidate scan quadratic over the whole library.
const TITLE_COMMON_TOKEN_LIMIT: usize = 200;

/// The words a title reading is identified by: four characters or more, no digits.
///
/// Digits are the first thing that varies between readings of one title — YouTube's own "(1)"
/// notification prefix, a "4K60" badge, a year — and the first thing OCR mangles. What survives is
/// the prose.
fn title_tokens(title: &str) -> BTreeSet<String> {
    title
        .split(|ch: char| !ch.is_alphanumeric())
        .filter_map(|word| {
            let lower = word.to_lowercase();
            if lower.chars().count() < 4 || lower.chars().any(|ch| ch.is_ascii_digit()) {
                return None;
            }
            Some(lower)
        })
        .collect()
}

/// Levenshtein distance, abandoned as soon as it provably exceeds `budget`.
fn within_edit_distance(a: &str, b: &str, budget: usize) -> bool {
    let left: Vec<char> = a.chars().collect();
    let right: Vec<char> = b.chars().collect();
    if left.len().abs_diff(right.len()) > budget {
        return false;
    }
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (i, lc) in left.iter().enumerate() {
        current[0] = i + 1;
        let mut row_best = current[0];
        for (j, rc) in right.iter().enumerate() {
            let cost = usize::from(lc != rc);
            current[j + 1] = (previous[j] + cost)
                .min(previous[j + 1] + 1)
                .min(current[j] + 1);
            row_best = row_best.min(current[j + 1]);
        }
        if row_best > budget {
            return false;
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()] <= budget
}

/// Whether two words are the same word as far as a title-bar OCR is concerned.
///
/// The distinction this draws is the whole reason merging is safe: a *mangled* word still looks
/// like its original ("Vlew"/"View", "Railwayto"/"Railway", "Segway"/"Skagway"), whereas a word
/// that genuinely differs between two videos does not ("Paris"/"London"). Everything else here
/// rests on that being able to tell them apart.
fn words_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    // One reading ran two words together or clipped a suffix.
    if short.chars().count() >= 4 && long.starts_with(short) {
        return true;
    }
    // Otherwise a few mangled characters, budgeted against the shorter word's length.
    within_edit_distance(a, b, (short.chars().count() / 3).max(1))
}

/// Whether two title readings are the same video.
///
/// Two conditions, and the second is the one doing the real work. A high shared-word share alone
/// still merges "Tirana to Saranda" with "Tirana to Vlora" — six of seven words agree. What
/// separates them is *where* the disagreement sits: OCR either mangles a word (which
/// [`words_match`] absorbs) or drops one, so its leftovers pile up on ONE side. A word swapped for
/// a different word leaves an orphan on BOTH sides, and that is a different video every time.
fn titles_match(a: &BTreeSet<String>, b: &BTreeSet<String>) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let right: Vec<&String> = b.iter().collect();
    let mut taken = vec![false; right.len()];
    let mut matched = 0usize;
    for word in a {
        for (index, other) in right.iter().enumerate() {
            if taken[index] || !words_match(word, other) {
                continue;
            }
            taken[index] = true;
            matched += 1;
            break;
        }
    }
    if a.len() - matched > 0 && b.len() - matched > 0 {
        return false;
    }
    (2 * matched) as f64 / (a.len() + b.len()) as f64 >= TITLE_MERGE_SIMILARITY
}

/// Collapses title readings that are the same video into one source, returning `group index ->
/// representative group index`.
///
/// **This is the single biggest correctness fix in the layer.** Grouping keys titles exactly (after
/// stripping punctuation), so every OCR wobble in a title bar splits one video into another
/// "source": measured on the live library, `Mountain Railway to ALASKA | White Pass & Yukon Route`
/// alone occupied seventeen groups — "Rail-way", "Railwayto", "Vlew", "Segway", plus YouTube's own
/// "(1)" prefix appearing on some frames and not others. Since variety here is *counted in sources*,
/// that inflated every diversity number the layer produces: a set could report sixteen videos and
/// show five near-identical frames of one train ride, which is precisely the false prior the whole
/// design exists to avoid.
///
/// Deliberately conservative — a high overlap threshold, digits ignored, short titles never merged —
/// because merging two genuinely different videos costs more than leaving one split.
pub fn canonical_groups(titles: &[&str]) -> Vec<usize> {
    let mut parent: Vec<usize> = (0..titles.len()).collect();
    fn find(parent: &mut Vec<usize>, mut index: usize) -> usize {
        while parent[index] != index {
            parent[index] = parent[parent[index]];
            index = parent[index];
        }
        index
    }

    let tokens: Vec<BTreeSet<String>> = titles.iter().map(|title| title_tokens(title)).collect();

    // Inverted index: only titles sharing at least one distinctive word are ever compared.
    let mut buckets: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, set) in tokens.iter().enumerate() {
        if set.len() < TITLE_MIN_TOKENS {
            continue;
        }
        for token in set {
            buckets.entry(token.as_str()).or_default().push(index);
        }
    }

    for (_token, candidates) in &buckets {
        if candidates.len() > TITLE_COMMON_TOKEN_LIMIT {
            continue;
        }
        for (offset, left) in candidates.iter().enumerate() {
            for right in candidates.iter().skip(offset + 1) {
                if find(&mut parent, *left) == find(&mut parent, *right) {
                    continue;
                }
                if titles_match(&tokens[*left], &tokens[*right]) {
                    let a = find(&mut parent, *left);
                    let b = find(&mut parent, *right);
                    parent[b] = a;
                }
            }
        }
    }

    (0..titles.len()).map(|index| find(&mut parent, index)).collect()
}

// ---------------------------------------------------------------------------------------------
// Derived records
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoRecord {
    /// More than one entry = a trip across a border. The image belongs to every one of these country sets.
    pub countries: Vec<String>,
    /// The title that says so, as it was read.
    pub title: String,
    pub source_group: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GeoStats {
    pub tagged_total: usize,
    /// Images in the library's videos, with a country or without.
    pub titled: usize,
    pub videos_placed: usize,
    /// Videos about a country rather than from it.
    pub news_skipped: usize,
    pub fiction_groups_skipped: usize,
    /// Videos that say they show a place no table here knows: the worklist.
    pub unplaced_videos: usize,
    pub unplaced_images: usize,
    pub countries_seen: usize,
    /// Distinct videos after collapsing OCR readings of one title — the real denominator behind
    /// every "N videos" figure in the app.
    pub sources: usize,
    /// How many chunk-plan groups those videos were spread across before merging. The gap is pure
    /// OCR jitter, and it is what used to be counted as variety.
    pub source_groups: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoFile {
    pub version: u32,
    pub generated_at: String,
    pub gazetteer_fingerprint: String,
    pub stats: GeoStats,
    pub images: BTreeMap<String, GeoRecord>,
    /// Titles this derive could not place, and how many images each accounts for. Also
    /// mirrored into the gazetteer as the hand-editable worklist — kept here too so the coverage
    /// view stays a pure function of this file rather than silently emptying when the gazetteer on
    /// disk is older than the records.
    #[serde(default)]
    pub unresolved: BTreeMap<String, u32>,
    /// Country -> distinct video sources, as of this derive.
    pub coverage: BTreeMap<String, usize>,
    /// The same map from the *previous* derive, so the coverage view can show movement without a
    /// fourth sidecar file. This is what turns the scoreboard into feedback for the capture loop.
    #[serde(default)]
    pub previous_coverage: BTreeMap<String, usize>,
}

pub fn geo_path(root: &Path) -> PathBuf {
    root.join(GEO_FILE_NAME)
}

/// The records, unless they are from before version 2: those hold places a model took from the pictures.
pub fn load_geo(root: &Path) -> Option<GeoFile> {
    std::fs::read_to_string(geo_path(root))
        .ok()
        .and_then(|text| serde_json::from_str::<GeoFile>(&text).ok())
        .filter(|file| file.version >= GEO_RECORDS_VERSION)
}

/// One video group from the chunk plan: the title as it was read, and the images it was read from.
pub struct SourceGroup<'a> {
    pub title: &'a str,
    pub member_hashes: &'a [String],
}

/// Rebuilds the whole geo layer. Pure over its inputs, so it is safe to run after every scan.
///
/// `now` is passed in rather than read from the clock so the derive stays deterministic and testable.
pub fn derive(groups: &[SourceGroup<'_>], gazetteer: &mut Gazetteer, previous: Option<&GeoFile>, now: String) -> GeoFile {
    let resolver = Resolver::new(gazetteer);

    // One video, one source — however many ways OCR read its title bar. Everything downstream
    // (variety counts, set building) works on these merged sources, never on raw plan
    // groups, because a raw group is a *title reading* and variety has to be counted in videos.
    let titles: Vec<&str> = groups.iter().map(|group| group.title).collect();
    let mut videos: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (index, video) in canonical_groups(&titles).into_iter().enumerate() {
        videos.entry(video).or_default().push(index);
    }

    let mut stats = GeoStats { source_groups: groups.len(), sources: videos.len(), ..GeoStats::default() };
    let mut unresolved: BTreeMap<String, u32> = BTreeMap::new();
    let mut records: BTreeMap<String, GeoRecord> = BTreeMap::new();

    for readings in videos.values() {
        let frames = |index: usize| groups[index].member_hashes.len();
        let images: usize = readings.iter().map(|&index| frames(index)).sum();
        stats.titled += images;
        // The reading with the most frames speaks for the video: its number is what the records
        // record, its title is what the worklist shows.
        let Some(speaker) = readings.iter().copied().max_by_key(|&index| (frames(index), std::cmp::Reverse(index))) else { continue };
        if resolver.is_fiction_title(groups[speaker].title) {
            stats.fiction_groups_skipped += 1;
            continue;
        }

        let places: Vec<(usize, TitlePlace)> = readings.iter().map(|&index| (index, resolver.place(groups[index].title))).collect();
        if places.iter().any(|(_, place)| *place == TitlePlace::NotAPlace) {
            continue;
        }
        // One reading may miss a name and another misread one, so a country counts when a quarter of the frames
        // whose title names any name it.
        let mut naming = 0;
        let mut named: BTreeMap<&String, usize> = BTreeMap::new();
        for (index, place) in &places {
            if let TitlePlace::Countries(countries) = place {
                naming += frames(*index);
                for country in countries {
                    *named.entry(country).or_insert(0) += frames(*index);
                }
            }
        }
        let countries: Vec<String> = named.iter().filter(|(_, by)| **by * 4 >= naming).map(|(country, _)| (*country).clone()).collect();
        let about = places.iter().any(|(_, place)| *place == TitlePlace::News);
        if about && naming * 2 < images {
            stats.news_skipped += 1;
            continue;
        }
        if countries.is_empty() {
            if places.iter().any(|(index, place)| *index == speaker && *place == TitlePlace::Unplaced) {
                stats.unplaced_videos += 1;
                stats.unplaced_images += images;
                *unresolved.entry(groups[speaker].title.to_string()).or_insert(0) += images as u32;
            }
            continue;
        }
        stats.videos_placed += 1;
        // Shown as the reason, so a reading that names them.
        let because = places
            .iter()
            .filter(|(_, place)| matches!(place, TitlePlace::Countries(of) if of.iter().any(|country| countries.contains(country))))
            .max_by_key(|(index, _)| (frames(*index), std::cmp::Reverse(*index)))
            .map_or(speaker, |(index, _)| *index);
        for hash in readings.iter().flat_map(|&index| groups[index].member_hashes) {
            let record = GeoRecord { countries: countries.clone(), title: groups[because].title.to_string(), source_group: Some(speaker) };
            records.insert(hash.clone(), record);
        }
    }

    stats.tagged_total = records.len();
    let coverage = source_counts(&records);
    stats.countries_seen = coverage.len();

    // The worklist is regenerated wholesale; the hand-written overrides are untouched.
    gazetteer.unresolved = unresolved.clone();
    gazetteer.note = GAZETTEER_NOTE.to_string();

    GeoFile {
        version: GEO_RECORDS_VERSION,
        generated_at: now,
        gazetteer_fingerprint: format!("{:016x}", resolver.fingerprint),
        stats,
        images: records,
        unresolved,
        coverage,
        previous_coverage: previous.map(|file| file.coverage.clone()).unwrap_or_default(),
    }
}

/// Every image of the video that `title` belongs to, whichever way its title was read.
pub fn images_of_video(groups: &[SourceGroup<'_>], title: &str) -> Vec<String> {
    let title = title.trim().to_lowercase();
    let titles: Vec<&str> = groups.iter().map(|group| group.title).collect();
    let videos = canonical_groups(&titles);
    let Some(video) = titles.iter().position(|other| other.trim().to_lowercase() == title).map(|index| videos[index]) else {
        return Vec::new();
    };
    (0..groups.len()).filter(|&index| videos[index] == video).flat_map(|index| groups[index].member_hashes.iter().cloned()).collect()
}

/// The source key an image counts under for variety purposes: its video, or itself when it is a
/// standalone screenshot. Two frames of one video are one source no matter how different they look.
fn source_key(hash: &str, record: &GeoRecord) -> String {
    match record.source_group {
        Some(index) => format!("g{index}"),
        None => format!("s{hash}"),
    }
}

/// Country -> number of distinct video sources.
pub fn source_counts(records: &BTreeMap<String, GeoRecord>) -> BTreeMap<String, usize> {
    let mut sources: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (hash, record) in records {
        let key = source_key(hash, record);
        for country in &record.countries {
            sources
                .entry(country.clone())
                .or_default()
                .insert(key.clone());
        }
    }
    sources
        .into_iter()
        .map(|(country, keys)| (country, keys.len()))
        .collect()
}

/// Country -> number of images.
pub fn image_counts(records: &BTreeMap<String, GeoRecord>) -> BTreeMap<String, usize> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for record in records.values() {
        for country in &record.countries {
            *counts.entry(country.clone()).or_insert(0) += 1;
        }
    }
    counts
}

// ---------------------------------------------------------------------------------------------
// Coverage view
// ---------------------------------------------------------------------------------------------

pub fn tier_for(sources: usize) -> &'static str {
    if sources == 0 {
        "empty"
    } else if sources <= SEED_CEILING {
        "seed"
    } else if sources < DIVERSITY_FLOOR {
        "thin"
    } else if sources < DEEP_FLOOR {
        "ready"
    } else {
        "deep"
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CountryCoverage {
    pub name: String,
    pub iso2: String,
    pub images: usize,
    pub sources: usize,
    pub tier: String,
    /// Change in sources since the previous derive — the capture loop's feedback signal.
    pub delta: i64,
    /// How many genuinely varied sets this country can currently fill.
    pub buildable_sets: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterCoverage {
    pub name: String,
    pub ready: usize,
    pub total: usize,
    pub countries: Vec<CountryCoverage>,
}

/// One line of the gazetteer worklist: a title the resolver could not place, and how many
/// images placing it would tag. Sorted by payoff so the top of the list is always the best next fix.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorklistEntry {
    pub location: String,
    pub images: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverageView {
    pub generated_at: String,
    pub clusters: Vec<ClusterCoverage>,
    pub tiers: BTreeMap<String, usize>,
    pub stats: GeoStats,
    /// Highest-payoff unplaced titles, straight from the gazetteer.
    pub worklist: Vec<WorklistEntry>,
    /// Countries tagged that are not in the reference list — usually a gazetteer override naming a
    /// country outside the 109, worth surfacing rather than silently dropping.
    pub off_reference: Vec<String>,
    pub gazetteer_path: String,
    pub total_reference: usize,
}

pub fn coverage_view(root: &Path, geo: &GeoFile) -> CoverageView {
    let images = image_counts(&geo.images);
    let mut tiers: BTreeMap<String, usize> = BTreeMap::new();
    let mut clusters: Vec<ClusterCoverage> = Vec::new();
    // On the very first derive there is nothing to compare against, and reporting every country as
    // a gain would read as "you just captured all of this" on a run that captured nothing.
    let has_baseline = !geo.previous_coverage.is_empty();

    for cluster_name in CLUSTER_ORDER {
        let mut countries: Vec<CountryCoverage> = Vec::new();
        for (name, iso2, cluster) in COUNTRIES {
            if cluster != cluster_name {
                continue;
            }
            let sources = geo.coverage.get(*name).copied().unwrap_or(0);
            let previous = geo.previous_coverage.get(*name).copied().unwrap_or(0);
            let tier = tier_for(sources).to_string();
            *tiers.entry(tier.clone()).or_insert(0) += 1;
            countries.push(CountryCoverage {
                name: name.to_string(),
                iso2: iso2.to_string(),
                images: images.get(*name).copied().unwrap_or(0),
                sources,
                tier,
                delta: if has_baseline { sources as i64 - previous as i64 } else { 0 },
                buildable_sets: sources / DIVERSITY_FLOOR,
            });
        }
        // Worst first: the view exists to show gaps, so the countries needing capture lead.
        countries.sort_by(|a, b| a.sources.cmp(&b.sources).then_with(|| a.name.cmp(&b.name)));
        let ready = countries
            .iter()
            .filter(|country| country.sources >= DIVERSITY_FLOOR)
            .count();
        let total = countries.len();
        clusters.push(ClusterCoverage {
            name: cluster_name.to_string(),
            ready,
            total,
            countries,
        });
    }

    // Biggest payoff first — the top of this list is always the best next gazetteer edit.
    let mut worklist: Vec<WorklistEntry> = geo
        .unresolved
        .iter()
        .map(|(location, images)| WorklistEntry {
            location: location.clone(),
            images: *images,
        })
        .collect();
    worklist.sort_by(|a, b| b.images.cmp(&a.images).then_with(|| a.location.cmp(&b.location)));
    worklist.truncate(WORKLIST_LIMIT);

    let reference: HashSet<&str> = COUNTRIES.iter().map(|(name, _, _)| *name).collect();
    let mut off_reference: Vec<String> = geo
        .coverage
        .keys()
        .filter(|name| !reference.contains(name.as_str()))
        .cloned()
        .collect();
    off_reference.sort();

    CoverageView {
        generated_at: geo.generated_at.clone(),
        clusters,
        tiers,
        stats: geo.stats.clone(),
        worklist,
        off_reference,
        gazetteer_path: gazetteer_path(root).to_string_lossy().to_string(),
        total_reference: COUNTRIES.len(),
    }
}

// ---------------------------------------------------------------------------------------------
// Sets
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoSet {
    pub id: String,
    pub kind: String,
    pub country: String,
    pub title: String,
    pub size: usize,
    /// Distinct videos the members came from. The number that actually predicts whether the set is
    /// worth practising on.
    pub sources: usize,
    /// How many frames had to be taken from a single video to fill the set. 1 is ideal.
    pub max_per_source: usize,
    /// `diverse` when every member came from a different video, `limited` otherwise. A limited set
    /// is still useful as reference — "this is what Liberia looks like" — but it is not practice.
    pub quality: String,
    pub members: Vec<String>,
    pub gazetteer_fingerprint: String,
    pub generated_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoSetsFile {
    pub version: u32,
    pub generated_at: String,
    pub target_size: usize,
    pub sets: Vec<GeoSet>,
}

pub fn sets_path(root: &Path) -> PathBuf {
    root.join(GEO_SETS_FILE_NAME)
}

/// One hand-excluded image. The name and timestamp are for the human reading the file — matching is
/// purely by the hash key, same as everything else in this layer.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoExclusion {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub excluded_at: String,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoExcludedFile {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub note: String,
    /// hash -> why/when. Delete a line here to let an image back into set building.
    #[serde(default)]
    pub excluded: BTreeMap<String, GeoExclusion>,
    /// As in [`Gazetteer`]: such a list is empty, and [`save_excluded`] refuses it.
    #[serde(skip)]
    pub unreadable: Option<String>,
}

pub fn excluded_path(root: &Path) -> PathBuf {
    root.join(GEO_EXCLUDED_FILE_NAME)
}

pub fn load_excluded(root: &Path) -> GeoExcludedFile {
    match read_sidecar(&excluded_path(root)) {
        Ok(file) => file.unwrap_or_default(),
        Err(error) => GeoExcludedFile { unreadable: Some(error), ..GeoExcludedFile::default() },
    }
}

pub fn save_excluded(root: &Path, file: &GeoExcludedFile) -> Result<(), String> {
    let json = serde_json::to_string_pretty(file)
        .map_err(|error| format!("Failed to serialize the exclusion list: {error}"))?;
    write_sidecar(&excluded_path(root), &json, file.unreadable.as_ref())
}

pub fn load_sets(root: &Path) -> Option<GeoSetsFile> {
    std::fs::read_to_string(sets_path(root))
        .ok()
        .and_then(|text| serde_json::from_str::<GeoSetsFile>(&text).ok())
}

/// Stable pseudo-random ordering key. Same inputs always give the same set, so rebuilding without
/// changing anything does not reshuffle sets the user has already looked at.
fn shuffle_key(seed: &str, value: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    seed.hash(&mut hasher);
    value.hash(&mut hasher);
    hasher.finish()
}

/// Builds country sets from the derived records.
///
/// Members are drawn one per video before any video is used twice, and the per-video allowance is
/// only raised when the country cannot otherwise fill a set. That keeps a rich country's sets fully
/// varied while still producing something openable for a country that only has one or two videos —
/// badged `limited` so the difference is never invisible.
/// `kinds` maps hash -> scene kind; `allowed` is the set of kinds a member may have. An image with
/// no kind yet is **kept** — the classifier is an optional pass, and silently emptying every set
/// until it has run would be a worse failure than letting a few interiors through.
pub fn build_sets(
    geo: &GeoFile,
    target_size: usize,
    excluded: &BTreeMap<String, GeoExclusion>,
    kinds: &BTreeMap<String, String>,
    allowed: &[String],
    now: String,
) -> GeoSetsFile {
    let target_size = target_size.max(1);
    let mut by_country: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for (hash, record) in &geo.images {
        // Hand-excluded images never enter the pool, so a rebuild can't quietly reinstate one.
        if excluded.contains_key(hash) {
            continue;
        }
        // A classified image must be an allowed kind; an unclassified one passes through.
        if let Some(kind) = kinds.get(hash) {
            if !allowed.iter().any(|value| value == kind) {
                continue;
            }
        }
        let key = source_key(hash, record);
        for country in &record.countries {
            by_country
                .entry(country.clone())
                .or_default()
                .entry(key.clone())
                .or_default()
                .push(hash.clone());
        }
    }

    let mut sets: Vec<GeoSet> = Vec::new();
    for (country, sources) in &by_country {
        // Deterministic ordering: sources shuffled by a stable key, frames within a source likewise.
        let mut source_keys: Vec<&String> = sources.keys().collect();
        source_keys.sort_by_key(|key| shuffle_key(country, key));

        let total_sources = source_keys.len();
        let set_count = (total_sources / target_size).max(1);

        for set_index in 0..set_count {
            // Non-overlapping source slices while the country is rich enough to afford them; a thin
            // country falls back to its whole pool for its single set.
            let slice: Vec<&&String> = if total_sources >= target_size {
                source_keys
                    .iter()
                    .skip(set_index * target_size)
                    .take(target_size)
                    .collect()
            } else {
                source_keys.iter().collect()
            };
            if slice.is_empty() {
                continue;
            }

            let mut members: Vec<String> = Vec::new();
            let mut used_sources: BTreeMap<&str, usize> = BTreeMap::new();
            let mut per_source = 0usize;
            // Round after round, allowing one more frame per video each time, until the set is full
            // or the pool is exhausted.
            while members.len() < target_size {
                per_source += 1;
                let before = members.len();
                for key in &slice {
                    if members.len() >= target_size {
                        break;
                    }
                    let mut frames = sources.get(**key).cloned().unwrap_or_default();
                    frames.sort_by_key(|hash| shuffle_key(country, hash));
                    if let Some(hash) = frames.get(per_source - 1) {
                        members.push(hash.clone());
                        *used_sources.entry(key.as_str()).or_insert(0) += 1;
                    }
                }
                if members.len() == before {
                    break; // pool exhausted
                }
            }
            if members.is_empty() {
                continue;
            }

            let achieved_max = used_sources.values().copied().max().unwrap_or(0);
            let quality = if used_sources.len() >= target_size && achieved_max <= 1 {
                "diverse"
            } else {
                "limited"
            };
            let title = if set_count > 1 {
                format!("{country} · {}", set_index + 1)
            } else {
                country.clone()
            };
            sets.push(GeoSet {
                id: format!("country:{}:{}", country.to_lowercase().replace(' ', "-"), set_index + 1),
                kind: "country".to_string(),
                country: country.clone(),
                title,
                size: members.len(),
                sources: used_sources.len(),
                max_per_source: achieved_max,
                quality: quality.to_string(),
                members,
                gazetteer_fingerprint: geo.gazetteer_fingerprint.clone(),
                generated_at: now.clone(),
            });
        }
    }

    // Best material first, then alphabetical. No id tiebreak: `sort_by` is stable, so sets of one
    // country keep their build order — comparing ids as strings would file "Brazil - 10" before
    // "Brazil - 2".
    sets.sort_by(|a, b| {
        b.sources
            .cmp(&a.sources)
            .then_with(|| a.country.cmp(&b.country))
    });

    GeoSetsFile {
        version: GEO_SCHEMA_VERSION,
        generated_at: now,
        target_size,
        sets,
    }
}

// ---------------------------------------------------------------------------------------------
// Freshness
//
// The Geo panel shows three vintages side by side — records, sets, and the exclusion list — written
// at three different moments by three different actions, one of them (`.image-categorizer-geo-
// excluded.json`) by ANOTHER APP entirely. A panel that simply paints what it last read is therefore
// showing a mixture with nothing on screen saying so, and it fails silently in both directions:
// coverage newer than the sets beside it, and sets still holding images excluded an hour ago.
//
// Exactness where it is available, ordering where it is not. "An excluded image is still a set
// member" is an intersection and cannot be wrong; "the gazetteer was edited after the last derive"
// is a question about write ORDER, and the files' own timestamps are the honest answer to it. No
// fourth store is introduced for any of this — everything compared here is already on disk.
// ---------------------------------------------------------------------------------------------

/// Everything the freshness check compares, gathered by the caller so this stays a pure function.
pub struct StatusInput<'a> {
    /// `None` when no sets have been built yet.
    pub sets: Option<&'a GeoSetsFile>,
    pub excluded: &'a BTreeMap<String, GeoExclusion>,
    /// hash -> effective scene kind: exactly the map `build_sets` filtered against.
    pub kinds: &'a BTreeMap<String, String>,
    pub allowed_kinds: &'a [String],
    /// Sidecar write times in epoch seconds, `None` when the file does not exist. Only their
    /// relative order is ever read.
    pub derived_at: Option<u64>,
    pub gazetteer_at: Option<u64>,
    pub sets_at: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeoStatus {
    pub has_records: bool,
    pub has_sets: bool,
    pub sets_count: usize,
    pub set_members: usize,
    pub target_size: usize,
    /// Straight out of the sets file, so the panel can date the sets independently of the records.
    pub sets_built_at: Option<String>,
    pub excluded_total: usize,
    /// Hand-excluded images STILL inside a built set — proof the sets predate the exclusion.
    pub excluded_in_sets: usize,
    /// Members since classified as a kind sets are not allowed to draw from.
    pub disallowed_in_sets: usize,
    pub records_newer_than_sets: bool,
    pub gazetteer_newer_than_records: bool,
    /// The gazetteer holds decisions the records have never been through.
    pub records_stale: bool,
    /// The sets no longer match the records, exclusions or kinds they were built from.
    pub sets_stale: bool,
    /// One sentence per problem, each naming the button that fixes it. Empty = the files agree.
    pub reasons: Vec<String>,
}

pub fn status(input: &StatusInput<'_>) -> GeoStatus {
    let mut excluded_in_sets: BTreeSet<&str> = BTreeSet::new();
    let mut disallowed_in_sets: BTreeSet<&str> = BTreeSet::new();
    let mut set_members = 0usize;

    for set in input.sets.iter().flat_map(|file| file.sets.iter()) {
        set_members += set.members.len();
        for hash in &set.members {
            if input.excluded.contains_key(hash) {
                excluded_in_sets.insert(hash.as_str());
            }
            // An unclassified member passes through `build_sets`, so only a member that HAS a kind
            // and is not an allowed one counts as drift. Anything stricter would report every set
            // as broken on a library that has never run the scene pass.
            if let Some(kind) = input.kinds.get(hash) {
                if !input.allowed_kinds.iter().any(|allowed| allowed == kind) {
                    disallowed_in_sets.insert(hash.as_str());
                }
            }
        }
    }

    let has_records = input.derived_at.is_some();
    let has_sets = input.sets.is_some_and(|file| !file.sets.is_empty());
    // Strictly greater, and `derive` writes the gazetteer just before the records: a derive can
    // never accuse itself of leaving the gazetteer unapplied.
    let gazetteer_newer_than_records = has_records && input.gazetteer_at > input.derived_at;
    let records_newer_than_sets = has_sets && input.derived_at > input.sets_at;

    let count = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut reasons: Vec<String> = Vec::new();
    if gazetteer_newer_than_records {
        reasons.push(
            "The gazetteer has been edited since the last derive, so the coverage below does not \
             include those decisions yet — press Derive Geo."
                .to_string(),
        );
    }
    if records_newer_than_sets {
        reasons.push(
            "These sets were built from an earlier derive than the coverage beside them — press \
             Build Country Sets to rebuild them from the current records."
                .to_string(),
        );
    }
    if !excluded_in_sets.is_empty() {
        reasons.push(format!(
            "{} still {} of a built set — press Build Country Sets to drop {}.",
            count(excluded_in_sets.len(), "hand-excluded image is", "hand-excluded images are"),
            if excluded_in_sets.len() == 1 { "a member" } else { "members" },
            if excluded_in_sets.len() == 1 { "it" } else { "them" },
        ));
    }
    if !disallowed_in_sets.is_empty() {
        reasons.push(format!(
            "{} since been classified as a scene kind sets may not use (allowed: {}) — press \
             Build Country Sets to drop {}.",
            count(disallowed_in_sets.len(), "set member has", "set members have"),
            if input.allowed_kinds.is_empty() {
                "none".to_string()
            } else {
                input.allowed_kinds.join(", ")
            },
            if disallowed_in_sets.len() == 1 { "it" } else { "them" },
        ));
    }

    GeoStatus {
        has_records,
        has_sets,
        sets_count: input.sets.map(|file| file.sets.len()).unwrap_or(0),
        set_members,
        target_size: input.sets.map(|file| file.target_size).unwrap_or(0),
        sets_built_at: input
            .sets
            .map(|file| file.generated_at.clone())
            .filter(|value| !value.is_empty()),
        excluded_total: input.excluded.len(),
        excluded_in_sets: excluded_in_sets.len(),
        disallowed_in_sets: disallowed_in_sets.len(),
        records_newer_than_sets,
        gazetteer_newer_than_records,
        records_stale: gazetteer_newer_than_records,
        sets_stale: records_newer_than_sets
            || !excluded_in_sets.is_empty()
            || !disallowed_in_sets.is_empty(),
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the built-in tables make of a title.
    fn place(title: &str) -> TitlePlace {
        Resolver::new(&Gazetteer::default()).place(title)
    }

    fn only(country: &str) -> TitlePlace {
        TitlePlace::Countries(vec![country.to_string()])
    }

    fn both(one: &str, other: &str) -> TitlePlace {
        TitlePlace::Countries(vec![one.to_string(), other.to_string()])
    }

    /// The images of one video per title, ten frames each, and what the derive makes of them.
    fn derived(titles: &[&str]) -> GeoFile {
        let members: Vec<Vec<String>> = (0..titles.len()).map(|video| (0..10).map(|frame| format!("v{video}f{frame}")).collect()).collect();
        let groups: Vec<SourceGroup> = titles.iter().zip(&members).map(|(title, member_hashes)| SourceGroup { title, member_hashes }).collect();
        derive(&groups, &mut Gazetteer::default(), None, "now".into())
    }

    fn record(country: &str, video: usize) -> GeoRecord {
        GeoRecord { countries: vec![country.into()], title: format!("Driving in {country}"), source_group: Some(video) }
    }

    fn file_of(images: BTreeMap<String, GeoRecord>) -> GeoFile {
        GeoFile {
            version: GEO_RECORDS_VERSION,
            generated_at: "now".into(),
            gazetteer_fingerprint: "0".into(),
            stats: GeoStats::default(),
            unresolved: BTreeMap::new(),
            coverage: source_counts(&images),
            previous_coverage: BTreeMap::new(),
            images,
        }
    }

    // Titles as they were read in the library this was made for, mistakes of the reader included.

    #[test]
    fn a_title_names_a_country_a_city_or_a_railway() {
        for (title, country) in [
            ("Driving in Serbia RS I Sremska Mitrovica Belgrade (4K Real Time) I Road Trip 7,om km", "Serbia"),
            ("Mumbai's Gritty Streets I Raw Street Life in India 4K", "India"),
            ("NLEX to EVIA Lifestyle Center, Cavite I [2K] POV Drive", "Philippines"),
            ("Cab Ride Santana d0 Livramento Palomas (Trem do Pampa) train driver•s", "Brazil"),
            ("Discover Lesotho by Car: Stunning Maseru to Maputsoe Road Trip Experience", "Lesotho"),
            ("9 This Town Has THE BEST QUALITY of LIFE in Colombiaco", "Colombia"),
            ("- Railway, BIH, Juty 2025) tram drive€s view 4K", "Bosnia and Herzegovina"),
            ("The Zimbabwe Nobody Talks About", "Zimbabwe"),
            ("Norway Now", "Norway"),
            ("Something Strange, a walk in Moscow", "Russia"),
            ("Kharkiv UA I The Old City That Refuses to Disappear 1 4K Driving POV I No Talking", "Ukraine"),
        ] {
            assert_eq!(place(title), only(country), "{title}");
        }
    }

    #[test]
    fn a_title_without_a_known_place_is_never_guessed_at() {
        for title in ["Unbelievable Train Moments Caught on Camera", "Peaceful Sunny Day Drive I Real Driving Sounds"] {
            assert_eq!(place(title), TitlePlace::Unplaced, "worth asking about: {title}");
        }
        for title in ["ARTMS 'Icarus' Official MV", "People are Creating INSANE Things with GPT-6 Astra", "Tour 4K)", ""] {
            assert_eq!(place(title), TitlePlace::Nothing, "{title}");
        }
    }

    #[test]
    fn a_country_named_inside_a_longer_name_does_not_count() {
        for title in ["Pyongyang, North Korea", "Pyongui Line, DPRK / North Korea (1)", "the border area of North Korea"] {
            assert_eq!(place(title), only("North Korea"), "{title}");
        }
        for title in ["Best drives of South America", "North America, Central America, and South America"] {
            assert!(!matches!(place(title), TitlePlace::Countries(_)), "{title}");
        }
        assert_eq!(place("coast road in Northern Ireland"), only("United Kingdom"), "not Ireland as well");
        assert_eq!(place("desert highway in New Mexico"), only("United States"), "not Mexico as well");
        assert_eq!(place("Newcastle in New South Wales"), only("Australia"));
        assert_eq!(place("Inner Mongolia, China"), only("China"));
        // Beside the longer name, not inside it, a country still counts.
        assert_eq!(place("a road through America"), only("United States"));
        assert_eq!(place("bridge between North Korea and South Korea"), both("North Korea", "South Korea"));
    }

    #[test]
    fn a_trip_across_a_border_belongs_to_both_and_a_comparison_to_none() {
        for (title, one, other) in [
            ("Driving across the Pyrenees mountains from France FR to Andorra AD", "Andorra", "France"),
            ("Mountain Railway to ALASKA I White Pass & Yukon Route Driver•s Vlew to Skagway", "Canada", "United States"),
            ("9 Driving Karakoram Highway I Pakistan PK to China CN I Epic Border Drive in 4K", "China", "Pakistan"),
            ("Freight Train Cab Ride I Kork (Germany) Muttenz Cargo Yard (Switzerland) 2026 4K", "Germany", "Switzerland"),
            ("Driving from Vilnius to Poland", "Lithuania", "Poland"),
        ] {
            assert_eq!(place(title), both(one, other), "{title}");
        }
        assert_eq!(place("How China Overtook Australia in Autonomous Mining in One Year"), TitlePlace::Nothing);
        assert_eq!(place("TRIPREPORT I Finnair AYI* Helsinki to Dallas Fort Worth I Airbus A350 1 OH-LWN"), TitlePlace::Nothing);
        // A city name beside a country is that country's, or no city at all.
        assert_eq!(place("Driving Along Japan•s Tropical Coast I Nichinan Phoenix Road Scenic Drive 4K"), only("Japan"));
        assert_eq!(place("Mumbai 4K - Driving Downtown - New York City Vibe - India"), only("India"));
        assert_eq!(place("Epic Drive Through an Alien Landscape 4K HDR I Hami's Yadan Grand Canyon, China"), only("China"));
    }

    #[test]
    fn a_name_that_is_also_a_word_needs_the_title_to_show_a_place() {
        assert_eq!(place("Crazy Road Trip in Jordan"), only("Jordan"));
        assert_eq!(place("How Jubilee Accidentally EXPOSED Jordan Peterson's 1 Trick"), TitlePlace::Nothing);
        assert_eq!(place("Driving in Georgia, 4K"), only("Georgia"));
        assert_eq!(place("Relaxing Drive. Subotica City Tour & Road to Mali Beograd 4K #serbia #"), only("Serbia"));
        assert_eq!(place("Crazy Road Trip To Petra, Jordan OJO IJordan Road Tripl"), only("Jordan"));
        for title in ["Atlanta, Georgia driving tour", "scenic Blue Ridge to Carters Lake I North Georgia Road Trip"] {
            assert_eq!(place(title), only("United States"), "{title}");
        }
        for title in ["• (2) Olho de Shiva - Acid Goa Trance (Old School)", "Nice view of the river from my window"] {
            assert!(!matches!(place(title), TitlePlace::Countries(_)), "{title}");
        }
    }

    #[test]
    fn a_video_about_a_country_is_not_a_picture_of_it() {
        for title in [
            "Why Russia Fears Europe•s Most Dangerous New Canal",
            "• (2) Update from Ukraine I Crazy! Kerch Bridge Damage is Worse than I thought",
            "China•s Military 1snt Ready for Combat",
            "RUSSIA IS BURNING: Putin's War Comes Home - VisualPolitik EN",
        ] {
            assert_eq!(place(title), TitlePlace::News, "{title}");
        }
    }

    #[test]
    fn a_strip_of_browser_tabs_is_not_a_title() {
        for title in [
            "Update from Ukraine I Big History Context Ø https://www.youtube.com/watch?v = -009GdTIPMQ Earth Now",
            "YouTube History Context Denmark Now",
            "9 File Edit Selection View Go Run Argentina driving",
        ] {
            assert_eq!(place(title), TitlePlace::Nothing, "{title}");
        }
    }

    #[test]
    fn a_place_is_known_with_and_without_its_accents() {
        for (title, country) in [("São Paulo", "Brazil"), ("Zürich", "Switzerland"), ("Sa\u{303}o Paulo", "Brazil"), ("Carreteras del PERÚ", "Peru")] {
            assert_eq!(place(title), only(country), "{title}");
        }
        assert_eq!(normalize("Đà Nẵng, Straße Ærø"), "da nang, strasse aero");
        assert_eq!(normalize("東京, Київ"), "東京, київ", "other scripts stay as they are");
    }

    #[test]
    fn decisions_reach_whole_titles_and_names_inside_them() {
        let mut gazetteer = Gazetteer::default();
        for (key, country) in [
            ("apache canyon", Some("United States")),
            ("Šiauliai bus station", Some("Lithuania")),
            ("île de ré", Some("France")),
            ("border run", Some("Finland, Sweden")),
            ("unbelievable train moments caught on camera", None),
            ("the hidden valley", None),
            ("georgia aquarium", Some("")),
        ] {
            // As the worklist stores it: lowercased.
            gazetteer.overrides.insert(key.to_lowercase(), country.map(String::from));
        }
        let r = Resolver::new(&gazetteer);
        assert_eq!(r.place("A hike in Apache Canyon"), only("United States"));
        assert_eq!(r.place("ŠIAULIAI bus station"), only("Lithuania"));
        assert_eq!(r.place("Ile de Re by bike"), only("France"));
        assert_eq!(r.place("Border run 4K"), both("Finland", "Sweden"));
        assert_eq!(r.place("Unbelievable Train Moments Caught on Camera"), TitlePlace::NotAPlace);
        // Rejected inside a title, a name says nothing; the rest of the title still does.
        assert_eq!(r.place("The Hidden Valley: a walk in Norway"), only("Norway"));
        assert!(!matches!(r.place("Georgia Aquarium walking tour"), TitlePlace::Countries(_)));
        // A decision about a title the rules call news.
        gazetteer.overrides.insert("what kyiv looks like during the war".into(), Some("Ukraine".into()));
        assert_eq!(Resolver::new(&gazetteer).place("What Kyiv looks like during the war"), only("Ukraine"));
    }

    #[test]
    fn a_video_takes_its_country_from_all_the_readings_of_its_title() {
        let geo = derived(&[
            "Mountain Railway to Kyoto Driver's View in Japan",
            "(1) Mountain Rail-way to Kyoto Driver's Vlew in Japan",
            "Exploring Empty BF4 Maps China",
            "Update from Ukraine I Great! Ukraine Strikes Russian Supplies",
            "Unbelievable Train Moments Caught on Camera",
        ]);
        assert_eq!((geo.stats.source_groups, geo.stats.sources), (5, 4), "two readings of one title are one video");
        assert_eq!(geo.coverage, BTreeMap::from([("Japan".to_string(), 1)]), "counted once however its title was read");
        assert_eq!((geo.images.len(), geo.stats.tagged_total, geo.stats.titled), (20, 20, 50));
        assert!(geo.images.values().all(|image| image.countries == ["Japan"] && image.title.contains("Kyoto")));
        assert_eq!((geo.stats.fiction_groups_skipped, geo.stats.news_skipped, geo.stats.videos_placed), (1, 1, 1));
        assert_eq!(geo.unresolved, BTreeMap::from([("Unbelievable Train Moments Caught on Camera".to_string(), 10)]));
        assert_eq!((geo.stats.unplaced_videos, geo.stats.unplaced_images), (1, 10));
    }

    #[test]
    fn one_misread_title_does_not_give_its_country_to_the_video() {
        let frames = |name: &str, count: usize| (0..count).map(|index| format!("{name}{index}")).collect::<Vec<_>>();
        let (good, bad) = (frames("good", 20), frames("bad", 2));
        let groups = [
            SourceGroup { title: "Evening walk along the river in Nigeria", member_hashes: &good },
            SourceGroup { title: "Evening walk along the river in Niger", member_hashes: &bad },
        ];
        let geo = derive(&groups, &mut Gazetteer::default(), None, "now".into());
        assert_eq!(geo.stats.sources, 1, "the test needs them to be one video");
        assert_eq!(geo.images["bad0"].countries, ["Nigeria"]);
        assert_eq!(images_of_video(&groups, "evening walk along the river in niger").len(), 22);
        assert!(images_of_video(&groups, "another title").is_empty());
    }

    #[test]
    fn a_decision_about_one_reading_holds_for_the_video() {
        let members: Vec<Vec<String>> = vec![vec!["a".into(), "b".into()], vec!["c".into()]];
        let groups = [
            SourceGroup { title: "Peaceful Sunny Day Drive Rio Bueno", member_hashes: &members[0] },
            SourceGroup { title: "(1) Peaceful Sunny Day Drlve Rio Bueno", member_hashes: &members[1] },
        ];
        let mut gazetteer = Gazetteer::default();
        assert_eq!(derive(&groups, &mut gazetteer, None, "now".into()).unresolved.len(), 1);
        gazetteer.overrides.insert("peaceful sunny day drive rio bueno".into(), Some("Chile".into()));
        assert_eq!(derive(&groups, &mut gazetteer, None, "now".into()).images["c"].countries, ["Chile"]);
        gazetteer.overrides.insert("peaceful sunny day drive rio bueno".into(), None);
        let rejected = derive(&groups, &mut gazetteer, None, "now".into());
        assert!(rejected.images.is_empty() && rejected.unresolved.is_empty(), "and it stops asking");
    }

    #[test]
    fn records_from_before_titles_are_not_used() {
        let dir = library("old-records");
        let old = r#"{"version":1,"generatedAt":"x","gazetteerFingerprint":"0","stats":{"described":3},"coverage":{},
            "images":{"h":{"countries":["China"],"raw":"China","source":"own","title":"t","confidence":"high"}}}"#;
        std::fs::write(geo_path(&dir), old).unwrap();
        assert!(load_geo(&dir).is_none(), "a set must not be built from what a model said");
        std::fs::write(geo_path(&dir), serde_json::to_string(&derived(&["Driving in Norway 4K"])).unwrap()).unwrap();
        assert_eq!(load_geo(&dir).unwrap().images.len(), 10);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A folder of its own under the temporary folder, empty.
    fn library(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("icat-geo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_typing_mistake_in_the_gazetteer_does_not_cost_the_decisions_in_it() {
        let dir = library("typo");
        let broken = "{ \"overrides\": { \"apache canyon\": \"United States\", } }";
        std::fs::write(gazetteer_path(&dir), broken).unwrap();
        let mut gazetteer = load_gazetteer(&dir);
        assert!(gazetteer.unreadable.is_some());
        derive(&[], &mut gazetteer, None, "now".into());
        let error = save_gazetteer(&dir, &gazetteer).unwrap_err();
        assert!(error.contains("Nothing was saved") && error.contains(GEO_GAZETTEER_FILE_NAME), "{error}");
        assert!(set_override(&dir, "somewhere", "reject", None).is_err());
        assert_eq!(std::fs::read_to_string(gazetteer_path(&dir)).unwrap(), broken, "the file is left as it was");

        // Corrected, and saved by an editor that puts a byte order mark in front.
        std::fs::write(gazetteer_path(&dir), format!("\u{feff}{}", broken.replace("\", }", "\" }"))).unwrap();
        assert!(set_override(&dir, "somewhere", "reject", None).unwrap().contains_key("apache canyon"));
        assert!(std::fs::read_dir(&dir).unwrap().count() == 1, "no temporary file is left");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unreadable_exclusion_list_is_not_replaced() {
        let dir = library("excluded");
        std::fs::write(excluded_path(&dir), "{ \"excluded\": { \"h1\": {}").unwrap();
        let mut file = load_excluded(&dir);
        assert!(file.unreadable.is_some());
        file.excluded.insert("h2".into(), GeoExclusion::default());
        assert!(save_excluded(&dir, &file).is_err());
        assert!(std::fs::read_to_string(excluded_path(&dir)).unwrap().contains("h1"));

        // The other app's file stays readable for it: no field of ours in it.
        std::fs::remove_file(excluded_path(&dir)).unwrap();
        file.unreadable = None;
        save_excluded(&dir, &file).unwrap();
        assert!(!std::fs::read_to_string(excluded_path(&dir)).unwrap().contains("unreadable"));
        assert_eq!(load_excluded(&dir).excluded.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_most_frames_from_one_video_is_counted_not_averaged() {
        // One frame each from three videos and seven from a fourth: ten frames, four videos.
        let geo = file_of((0..10).map(|index| (format!("h{index}"), record("Peru", index.min(3)))).collect());
        let built = build_sets(&geo, 10, &BTreeMap::new(), &BTreeMap::new(), &[], String::new());
        assert_eq!((built.sets[0].sources, built.sets[0].max_per_source), (4, 7));
    }

    #[test]
    fn worklist_decisions_write_the_same_file_a_hand_edit_would() {
        let dir = std::env::temp_dir().join(format!("icat-override-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut seeded = Gazetteer::default();
        seeded.fiction_title_patterns.push("exploring empty maps".into());
        seeded.overrides.insert("kept by hand".into(), Some("Finland".into()));
        save_gazetteer(&dir, &seeded).unwrap();

        // Case, surrounding whitespace and a sloppy route separator all normalize on the way in, so
        // the stored line is indistinguishable from one typed into the file.
        set_override(&dir, "  Skagway, Alaska ", "place", Some(" United States ")).unwrap();
        set_override(&dir, "Border Run", "place", Some("Finland ,, Sweden,")).unwrap();
        set_override(&dir, "A Marble Quarry", "reject", None).unwrap();

        let after = load_gazetteer(&dir);
        assert_eq!(after.overrides.get("skagway, alaska"), Some(&Some("United States".to_string())));
        assert_eq!(after.overrides.get("border run"), Some(&Some("Finland, Sweden".to_string())));
        assert_eq!(after.overrides.get("a marble quarry"), Some(&None));
        assert_eq!(
            after.overrides.get("kept by hand"),
            Some(&Some("Finland".to_string())),
            "an unrelated hand-written line must survive a decision made from the UI"
        );
        assert_eq!(after.fiction_title_patterns, vec!["exploring empty maps".to_string()]);

        // And the resolver reads back exactly what the UI wrote — the point of the whole loop.
        let resolver = Resolver::new(&after);
        assert_eq!(resolver.place("Skagway, Alaska"), only("United States"));
        assert_eq!(resolver.place("Border run"), both("Finland", "Sweden"));
        assert_eq!(resolver.place("A marble quarry"), TitlePlace::NotAPlace);

        // Undo deletes the line rather than recording a decision of its own.
        set_override(&dir, "Skagway, Alaska", "clear", None).unwrap();
        assert!(!load_gazetteer(&dir).overrides.contains_key("skagway, alaska"));

        // A place with nothing typed in it must not be stored as a rejection by accident.
        assert!(set_override(&dir, "Somewhere", "place", Some("  ,  ")).is_err());
        assert!(set_override(&dir, "   ", "reject", None).is_err());
        assert!(set_override(&dir, "Somewhere", "sideways", None).is_err());
        assert!(!load_gazetteer(&dir).overrides.contains_key("somewhere"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ocr_readings_of_one_title_collapse_into_one_source() {
        // Every one of these is the same video: YouTube's "(1)" prefix comes and goes, a badge is
        // dropped, and OCR mangles a letter or two. Exact keying filed them as five videos, which
        // is five times the variety the library actually has.
        let titles = vec![
            "(1) Mountain Railway to ALASKA I White Pass & Yukon Route Driver's View to Skagway",
            "Mountain Railway to ALASKA | White Pass & Yukon Route Driver's View to Skagway",
            "(1) 4K60 Mountain Rail-way to ALASKA I White Pass & Yukon Route Driver's Vlew to Skagway",
            "(1) Mountain Railwayto ALASKA I White pass & Yukon Route Driver•s View to Segway",
            "Walking in Kyoto at night - a completely different video",
        ];
        let canonical = canonical_groups(&titles);
        assert_eq!(canonical[0], canonical[1]);
        assert_eq!(canonical[0], canonical[2]);
        assert_eq!(canonical[0], canonical[3]);
        assert_ne!(canonical[0], canonical[4], "an unrelated title must not be swallowed");
    }

    #[test]
    fn two_videos_from_one_series_are_not_merged() {
        // The failure mode that decides the threshold: same channel, same wording, different
        // country. Merging these would hand one video's frames to the other's country.
        let titles = vec![
            "[4K] PARIS 2025 Aerial Drone Relaxation Film UHD FRANCE",
            "[4K] LONDON 2025 Aerial Drone Relaxation Film UHD ENGLAND",
            "Driving from Tirana to Saranda Albania real time",
            "Driving from Tirana to Vlora Albania real time",
        ];
        let canonical = canonical_groups(&titles);
        assert_ne!(canonical[0], canonical[1], "different country, same series");
        assert_ne!(canonical[2], canonical[3], "different route, same series");
    }

    #[test]
    fn fiction_titles_are_detected_from_the_group_title() {
        let r = Resolver::new(&Gazetteer::default());
        assert!(r.is_fiction_title("Exploring Empty BF4 Maps"));
        assert!(r.is_fiction_title("Exploring Halo 3 Maps"));
        assert!(!r.is_fiction_title("Driving across the Pyrenees - YouTube"));
    }

    #[test]
    fn sets_prefer_one_frame_per_video_and_badge_thin_countries() {
        // 20 videos, 3 frames each -> a fully diverse set.
        let mut images = BTreeMap::new();
        for video in 0..20 {
            for frame in 0..3 {
                images.insert(format!("rich{video}_{frame}"), record("Japan", video));
            }
        }
        // 2 videos, 30 frames each -> the Canada shape.
        for video in 100..102 {
            for frame in 0..30 {
                images.insert(format!("thin{video}_{frame}"), record("Canada", video));
            }
        }
        let geo = file_of(images);
        let built = build_sets(&geo, 16, &BTreeMap::new(), &BTreeMap::new(), &[], "now".into());

        let japan = built.sets.iter().find(|s| s.country == "Japan").unwrap();
        assert_eq!(japan.size, 16);
        assert_eq!(japan.sources, 16, "one frame per video when the country can afford it");
        assert_eq!(japan.quality, "diverse");

        let canada = built.sets.iter().find(|s| s.country == "Canada").unwrap();
        assert_eq!(canada.size, 16, "thin countries still fill a set");
        assert_eq!(canada.sources, 2);
        assert_eq!(canada.quality, "limited", "but are never passed off as varied");

        // Rebuilding is stable — no reshuffling of a set already reviewed.
        let again = build_sets(&geo, 16, &BTreeMap::new(), &BTreeMap::new(), &[], "later".into());
        let japan_again = again.sets.iter().find(|s| s.country == "Japan").unwrap();
        assert_eq!(japan.members, japan_again.members);

        // A hand-excluded image must stay out of every rebuild — that is the whole point of the
        // exclusion file, and a rebuild silently reinstating one would make the action pointless.
        let mut excluded = BTreeMap::new();
        for hash in &japan.members {
            excluded.insert(hash.clone(), GeoExclusion::default());
        }
        let pruned = build_sets(&geo, 16, &excluded, &BTreeMap::new(), &[], "later".into());
        let japan_pruned = pruned.sets.iter().find(|s| s.country == "Japan").unwrap();
        assert!(
            japan_pruned.members.iter().all(|hash| !excluded.contains_key(hash)),
            "no excluded hash may reappear"
        );
        // Canada was untouched, so it must be unaffected by Japan's exclusions.
        assert!(pruned.sets.iter().any(|s| s.country == "Canada"));
    }

    #[test]
    fn scene_kinds_filter_set_membership_but_only_once_classified() {
        let geo = file_of((0..20).map(|video| (format!("h{video}"), record("Japan", video))).collect());
        let allowed = vec!["outdoor".to_string()];

        // Nothing classified yet: the filter must not empty the set — an optional pass that has
        // not run should degrade to "no filtering", not to "no images".
        let unclassified = build_sets(&geo, 16, &BTreeMap::new(), &BTreeMap::new(), &allowed, "now".into());
        assert_eq!(unclassified.sets.iter().find(|s| s.country == "Japan").unwrap().size, 16);

        // Half indoor: only the outdoor half may be drawn on.
        let mut kinds = BTreeMap::new();
        for video in 0..20 {
            let kind = if video % 2 == 0 { "outdoor" } else { "indoor" };
            kinds.insert(format!("h{video}"), kind.to_string());
        }
        let filtered = build_sets(&geo, 16, &BTreeMap::new(), &kinds, &allowed, "now".into());
        let japan = filtered.sets.iter().find(|s| s.country == "Japan").unwrap();
        assert_eq!(japan.size, 10, "only the ten outdoor images remain");
        assert!(japan.members.iter().all(|hash| kinds[hash] == "outdoor"));
    }

    fn sets_of(members: &[&str]) -> GeoSetsFile {
        GeoSetsFile {
            version: GEO_SCHEMA_VERSION,
            generated_at: "2026-08-03T12:00:00.000Z".into(),
            target_size: 16,
            sets: vec![GeoSet {
                id: "country:japan:1".into(),
                kind: "country".into(),
                country: "Japan".into(),
                title: "Japan".into(),
                size: members.len(),
                sources: members.len(),
                max_per_source: 1,
                quality: "diverse".into(),
                members: members.iter().map(|hash| hash.to_string()).collect(),
                gazetteer_fingerprint: "0".into(),
                generated_at: "2026-08-03T12:00:00.000Z".into(),
            }],
        }
    }

    static EMPTY_KINDS: BTreeMap<String, String> = BTreeMap::new();

    /// The everything-agrees baseline: derived at 100, gazetteer written just before it, sets built
    /// after. Each test then overrides the one field it is about.
    fn status_input<'a>(
        sets: &'a GeoSetsFile,
        excluded: &'a BTreeMap<String, GeoExclusion>,
    ) -> StatusInput<'a> {
        StatusInput {
            sets: Some(sets),
            excluded,
            kinds: &EMPTY_KINDS,
            allowed_kinds: &[],
            derived_at: Some(100),
            gazetteer_at: Some(90),
            sets_at: Some(110),
        }
    }

    #[test]
    fn status_is_quiet_when_every_sidecar_agrees() {
        let sets = sets_of(&["a", "b"]);
        let excluded = BTreeMap::new();
        let status = status(&status_input(&sets, &excluded));
        assert!(!status.records_stale && !status.sets_stale);
        assert!(status.reasons.is_empty(), "{:?}", status.reasons);
        assert_eq!(status.set_members, 2);
        assert_eq!(status.sets_built_at.as_deref(), Some("2026-08-03T12:00:00.000Z"));
    }

    #[test]
    fn status_reports_an_exclusion_the_sets_predate() {
        // The super-image-viewer case: another app wrote the exclusion while this window sat on a
        // set list built before it. Nothing about the timestamps says so — only the intersection.
        let sets = sets_of(&["a", "b"]);
        let mut excluded = BTreeMap::new();
        excluded.insert("b".to_string(), GeoExclusion::default());
        let status = status(&status_input(&sets, &excluded));
        assert_eq!(status.excluded_in_sets, 1);
        assert!(status.sets_stale);
        assert_eq!(status.reasons.len(), 1);
        assert!(status.reasons[0].contains("1 hand-excluded image is"), "{:?}", status.reasons);
    }

    #[test]
    fn status_reports_a_member_since_classified_out_of_bounds() {
        let sets = sets_of(&["a", "b"]);
        let excluded = BTreeMap::new();
        let kinds: BTreeMap<String, String> =
            [("b".to_string(), "person".to_string())].into_iter().collect();
        let allowed = vec!["outdoor".to_string()];
        let status = status(&StatusInput {
            kinds: &kinds,
            allowed_kinds: &allowed,
            ..status_input(&sets, &excluded)
        });
        assert_eq!(status.disallowed_in_sets, 1);
        assert!(status.sets_stale);
        // An unclassified member is not drift: `build_sets` lets it through, so the report must too.
        assert_eq!(status.excluded_in_sets, 0);
    }

    #[test]
    fn status_reads_write_order_for_the_two_it_cannot_intersect() {
        let sets = sets_of(&["a"]);
        let excluded = BTreeMap::new();

        // Gazetteer edited after the derive: the records have not been through those decisions.
        let edited = status(&StatusInput {
            gazetteer_at: Some(120),
            ..status_input(&sets, &excluded)
        });
        assert!(edited.gazetteer_newer_than_records && edited.records_stale);

        // Re-derived after the sets were built: the sets are the older half of the screen.
        let rederived = status(&StatusInput {
            derived_at: Some(200),
            ..status_input(&sets, &excluded)
        });
        assert!(rederived.records_newer_than_sets && rederived.sets_stale);

        // A derive writes the gazetteer immediately before the records, so equal stamps — the
        // common case on a fast machine — must not accuse the derive of leaving work undone.
        let same_second = status(&StatusInput {
            gazetteer_at: Some(100),
            ..status_input(&sets, &excluded)
        });
        assert!(!same_second.gazetteer_newer_than_records);
    }

    #[test]
    fn status_says_nothing_before_the_first_derive() {
        let excluded = BTreeMap::new();
        let kinds = BTreeMap::new();
        let status = status(&StatusInput {
            sets: None,
            excluded: &excluded,
            kinds: &kinds,
            allowed_kinds: &[],
            derived_at: None,
            gazetteer_at: Some(90),
            sets_at: None,
        });
        assert!(!status.has_records && !status.has_sets);
        assert!(status.reasons.is_empty(), "an empty library is not out of date");
    }
}
