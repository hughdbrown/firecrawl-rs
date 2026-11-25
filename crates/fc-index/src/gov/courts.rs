//! Courts by CourtListener ID, for court, court-type and jurisdiction labels and filters.

/// One court.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Court {
    pub id: &'static str,
    pub jurisdiction: &'static str,
    pub kind: &'static str,
    pub name: &'static str,
}

/// The `courtType` filter values.
pub const COURT_TYPES: &[&str] = &[
    "federal-supreme",
    "federal-appellate",
    "federal-district",
    "federal-bankruptcy",
    "federal-special",
    "military",
    "state-supreme",
    "state-appellate",
    "state-trial",
    "state-special",
    "state-attorney-general",
];

/// The static form of a `courtType` value.
#[must_use]
pub fn court_type(raw: &str) -> Option<&'static str> {
    COURT_TYPES.iter().find(|t| **t == raw).copied()
}

#[must_use]
pub(super) fn find(id: &str) -> Option<&'static Court> {
    COURTS.iter().find(|c| c.id == id)
}

#[must_use]
pub(super) fn known(id: &str) -> bool {
    find(id).is_some()
}

#[must_use]
pub(super) fn by_name(name: &str) -> Option<&'static str> {
    let squash = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase()
    };
    let wanted = squash(name);
    COURTS
        .iter()
        .find(|c| squash(c.name) == wanted)
        .map(|c| c.id)
}

/// IDs of the courts of a jurisdiction and type. Empty when neither is given.
#[must_use]
pub fn courts_where(jurisdiction: Option<&str>, kind: Option<&str>) -> Vec<&'static str> {
    if jurisdiction.is_none() && kind.is_none() {
        return Vec::new();
    }
    COURTS
        .iter()
        .filter(|c| jurisdiction.is_none_or(|j| c.jurisdiction == j))
        .filter(|c| kind.is_none_or(|k| c.kind == k))
        .map(|c| c.id)
        .collect()
}

const fn court(
    id: &'static str,
    jurisdiction: &'static str,
    kind: &'static str,
    name: &'static str,
) -> Court {
    Court {
        id,
        jurisdiction,
        kind,
        name,
    }
}

#[rustfmt::skip]
const COURTS: &[Court] = &[
    court("scotus", "us", "federal-supreme", "Supreme Court of the United States"),
    court("ca1", "us", "federal-appellate", "Court of Appeals for the First Circuit"),
    court("ca2", "us", "federal-appellate", "Court of Appeals for the Second Circuit"),
    court("ca3", "us", "federal-appellate", "Court of Appeals for the Third Circuit"),
    court("ca4", "us", "federal-appellate", "Court of Appeals for the Fourth Circuit"),
    court("ca5", "us", "federal-appellate", "Court of Appeals for the Fifth Circuit"),
    court("ca6", "us", "federal-appellate", "Court of Appeals for the Sixth Circuit"),
    court("ca7", "us", "federal-appellate", "Court of Appeals for the Seventh Circuit"),
    court("ca8", "us", "federal-appellate", "Court of Appeals for the Eighth Circuit"),
    court("ca9", "us", "federal-appellate", "Court of Appeals for the Ninth Circuit"),
    court("ca10", "us", "federal-appellate", "Court of Appeals for the Tenth Circuit"),
    court("ca11", "us", "federal-appellate", "Court of Appeals for the Eleventh Circuit"),
    court("cadc", "us", "federal-appellate", "Court of Appeals for the D.C. Circuit"),
    court("cafc", "us", "federal-appellate", "Court of Appeals for the Federal Circuit"),
    court("almd", "us", "federal-district", "District Court, M.D. Alabama"),
    court("alnd", "us", "federal-district", "District Court, N.D. Alabama"),
    court("alsd", "us", "federal-district", "District Court, S.D. Alabama"),
    court("akd", "us", "federal-district", "District Court, D. Alaska"),
    court("azd", "us", "federal-district", "District Court, D. Arizona"),
    court("ared", "us", "federal-district", "District Court, E.D. Arkansas"),
    court("arwd", "us", "federal-district", "District Court, W.D. Arkansas"),
    court("cacd", "us", "federal-district", "District Court, C.D. California"),
    court("caed", "us", "federal-district", "District Court, E.D. California"),
    court("cand", "us", "federal-district", "District Court, N.D. California"),
    court("casd", "us", "federal-district", "District Court, S.D. California"),
    court("cod", "us", "federal-district", "District Court, D. Colorado"),
    court("ctd", "us", "federal-district", "District Court, D. Connecticut"),
    court("ded", "us", "federal-district", "District Court, D. Delaware"),
    court("dcd", "us", "federal-district", "District Court, District of Columbia"),
    court("flmd", "us", "federal-district", "District Court, M.D. Florida"),
    court("flnd", "us", "federal-district", "District Court, N.D. Florida"),
    court("flsd", "us", "federal-district", "District Court, S.D. Florida"),
    court("gamd", "us", "federal-district", "District Court, M.D. Georgia"),
    court("gand", "us", "federal-district", "District Court, N.D. Georgia"),
    court("gasd", "us", "federal-district", "District Court, S.D. Georgia"),
    court("hid", "us", "federal-district", "District Court, D. Hawaii"),
    court("idd", "us", "federal-district", "District Court, D. Idaho"),
    court("ilcd", "us", "federal-district", "District Court, C.D. Illinois"),
    court("ilnd", "us", "federal-district", "District Court, N.D. Illinois"),
    court("ilsd", "us", "federal-district", "District Court, S.D. Illinois"),
    court("innd", "us", "federal-district", "District Court, N.D. Indiana"),
    court("insd", "us", "federal-district", "District Court, S.D. Indiana"),
    court("iand", "us", "federal-district", "District Court, N.D. Iowa"),
    court("iasd", "us", "federal-district", "District Court, S.D. Iowa"),
    court("ksd", "us", "federal-district", "District Court, D. Kansas"),
    court("kyed", "us", "federal-district", "District Court, E.D. Kentucky"),
    court("kywd", "us", "federal-district", "District Court, W.D. Kentucky"),
    court("laed", "us", "federal-district", "District Court, E.D. Louisiana"),
    court("lamd", "us", "federal-district", "District Court, M.D. Louisiana"),
    court("lawd", "us", "federal-district", "District Court, W.D. Louisiana"),
    court("med", "us", "federal-district", "District Court, D. Maine"),
    court("mdd", "us", "federal-district", "District Court, D. Maryland"),
    court("mad", "us", "federal-district", "District Court, D. Massachusetts"),
    court("mied", "us", "federal-district", "District Court, E.D. Michigan"),
    court("miwd", "us", "federal-district", "District Court, W.D. Michigan"),
    court("mnd", "us", "federal-district", "District Court, D. Minnesota"),
    court("msnd", "us", "federal-district", "District Court, N.D. Mississippi"),
    court("mssd", "us", "federal-district", "District Court, S.D. Mississippi"),
    court("moed", "us", "federal-district", "District Court, E.D. Missouri"),
    court("mowd", "us", "federal-district", "District Court, W.D. Missouri"),
    court("mtd", "us", "federal-district", "District Court, D. Montana"),
    court("ned", "us", "federal-district", "District Court, D. Nebraska"),
    court("nvd", "us", "federal-district", "District Court, D. Nevada"),
    court("nhd", "us", "federal-district", "District Court, D. New Hampshire"),
    court("njd", "us", "federal-district", "District Court, D. New Jersey"),
    court("nmd", "us", "federal-district", "District Court, D. New Mexico"),
    court("nyed", "us", "federal-district", "District Court, E.D. New York"),
    court("nynd", "us", "federal-district", "District Court, N.D. New York"),
    court("nysd", "us", "federal-district", "District Court, S.D. New York"),
    court("nywd", "us", "federal-district", "District Court, W.D. New York"),
    court("nced", "us", "federal-district", "District Court, E.D. North Carolina"),
    court("ncmd", "us", "federal-district", "District Court, M.D. North Carolina"),
    court("ncwd", "us", "federal-district", "District Court, W.D. North Carolina"),
    court("ndd", "us", "federal-district", "District Court, D. North Dakota"),
    court("ohnd", "us", "federal-district", "District Court, N.D. Ohio"),
    court("ohsd", "us", "federal-district", "District Court, S.D. Ohio"),
    court("oked", "us", "federal-district", "District Court, E.D. Oklahoma"),
    court("oknd", "us", "federal-district", "District Court, N.D. Oklahoma"),
    court("okwd", "us", "federal-district", "District Court, W.D. Oklahoma"),
    court("ord", "us", "federal-district", "District Court, D. Oregon"),
    court("paed", "us", "federal-district", "District Court, E.D. Pennsylvania"),
    court("pamd", "us", "federal-district", "District Court, M.D. Pennsylvania"),
    court("pawd", "us", "federal-district", "District Court, W.D. Pennsylvania"),
    court("rid", "us", "federal-district", "District Court, D. Rhode Island"),
    court("scd", "us", "federal-district", "District Court, D. South Carolina"),
    court("sdd", "us", "federal-district", "District Court, D. South Dakota"),
    court("tned", "us", "federal-district", "District Court, E.D. Tennessee"),
    court("tnmd", "us", "federal-district", "District Court, M.D. Tennessee"),
    court("tnwd", "us", "federal-district", "District Court, W.D. Tennessee"),
    court("txed", "us", "federal-district", "District Court, E.D. Texas"),
    court("txnd", "us", "federal-district", "District Court, N.D. Texas"),
    court("txsd", "us", "federal-district", "District Court, S.D. Texas"),
    court("txwd", "us", "federal-district", "District Court, W.D. Texas"),
    court("utd", "us", "federal-district", "District Court, D. Utah"),
    court("vtd", "us", "federal-district", "District Court, D. Vermont"),
    court("vaed", "us", "federal-district", "District Court, E.D. Virginia"),
    court("vawd", "us", "federal-district", "District Court, W.D. Virginia"),
    court("waed", "us", "federal-district", "District Court, E.D. Washington"),
    court("wawd", "us", "federal-district", "District Court, W.D. Washington"),
    court("wvnd", "us", "federal-district", "District Court, N.D. West Virginia"),
    court("wvsd", "us", "federal-district", "District Court, S.D. West Virginia"),
    court("wied", "us", "federal-district", "District Court, E.D. Wisconsin"),
    court("wiwd", "us", "federal-district", "District Court, W.D. Wisconsin"),
    court("wyd", "us", "federal-district", "District Court, D. Wyoming"),
    court("gud", "us", "federal-district", "District Court, D. Guam"),
    court("nmid", "us", "federal-district", "District Court, Northern Mariana Islands"),
    court("prd", "us", "federal-district", "District Court, D. Puerto Rico"),
    court("vid", "us", "federal-district", "District Court, Virgin Islands"),
    court("almb", "us", "federal-bankruptcy", "United States Bankruptcy Court, M.D. Alabama"),
    court("alnb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Alabama"),
    court("alsb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. Alabama"),
    court("akb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Alaska"),
    court("azb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Arizona"),
    court("areb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Arkansas"),
    court("arwb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Arkansas"),
    court("cacb", "us", "federal-bankruptcy", "United States Bankruptcy Court, C.D. California"),
    court("caeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. California"),
    court("canb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. California"),
    court("casb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. California"),
    court("cob", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Colorado"),
    court("ctb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Connecticut"),
    court("deb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Delaware"),
    court("dcb", "us", "federal-bankruptcy", "United States Bankruptcy Court, District of Columbia"),
    court("flmb", "us", "federal-bankruptcy", "United States Bankruptcy Court, M.D. Florida"),
    court("flnb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Florida"),
    court("flsb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. Florida"),
    court("gamb", "us", "federal-bankruptcy", "United States Bankruptcy Court, M.D. Georgia"),
    court("ganb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Georgia"),
    court("gasb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. Georgia"),
    court("hib", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Hawaii"),
    court("idb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Idaho"),
    court("ilcb", "us", "federal-bankruptcy", "United States Bankruptcy Court, C.D. Illinois"),
    court("ilnb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Illinois"),
    court("ilsb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. Illinois"),
    court("innb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Indiana"),
    court("insb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. Indiana"),
    court("ianb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Iowa"),
    court("iasb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. Iowa"),
    court("ksb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Kansas"),
    court("kyeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Kentucky"),
    court("kywb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Kentucky"),
    court("laeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Louisiana"),
    court("lamb", "us", "federal-bankruptcy", "United States Bankruptcy Court, M.D. Louisiana"),
    court("lawb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Louisiana"),
    court("meb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Maine"),
    court("mdb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Maryland"),
    court("mab", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Massachusetts"),
    court("mieb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Michigan"),
    court("miwb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Michigan"),
    court("mnb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Minnesota"),
    court("msnb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Mississippi"),
    court("mssb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. Mississippi"),
    court("moeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Missouri"),
    court("mowb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Missouri"),
    court("mtb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Montana"),
    court("nebraskab", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Nebraska"),
    court("nvb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Nevada"),
    court("nhb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. New Hampshire"),
    court("njb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. New Jersey"),
    court("nmb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. New Mexico"),
    court("nyeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. New York"),
    court("nynb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. New York"),
    court("nysb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. New York"),
    court("nywb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. New York"),
    court("nceb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. North Carolina"),
    court("ncmb", "us", "federal-bankruptcy", "United States Bankruptcy Court, M.D. North Carolina"),
    court("ncwb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. North Carolina"),
    court("ndb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. North Dakota"),
    court("ohnb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Ohio"),
    court("ohsb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. Ohio"),
    court("okeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Oklahoma"),
    court("oknb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Oklahoma"),
    court("okwb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Oklahoma"),
    court("orb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Oregon"),
    court("paeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Pennsylvania"),
    court("pamb", "us", "federal-bankruptcy", "United States Bankruptcy Court, M.D. Pennsylvania"),
    court("pawb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Pennsylvania"),
    court("rib", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Rhode Island"),
    court("scb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. South Carolina"),
    court("sdb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. South Dakota"),
    court("tneb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Tennessee"),
    court("tnmb", "us", "federal-bankruptcy", "United States Bankruptcy Court, M.D. Tennessee"),
    court("tnwb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Tennessee"),
    court("txeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Texas"),
    court("txnb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. Texas"),
    court("txsb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. Texas"),
    court("txwb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Texas"),
    court("utb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Utah"),
    court("vtb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Vermont"),
    court("vaeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Virginia"),
    court("vawb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Virginia"),
    court("waeb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Washington"),
    court("wawb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Washington"),
    court("wvnb", "us", "federal-bankruptcy", "United States Bankruptcy Court, N.D. West Virginia"),
    court("wvsb", "us", "federal-bankruptcy", "United States Bankruptcy Court, S.D. West Virginia"),
    court("wieb", "us", "federal-bankruptcy", "United States Bankruptcy Court, E.D. Wisconsin"),
    court("wiwb", "us", "federal-bankruptcy", "United States Bankruptcy Court, W.D. Wisconsin"),
    court("wyb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Wyoming"),
    court("prb", "us", "federal-bankruptcy", "United States Bankruptcy Court, D. Puerto Rico"),
    court("uscfc", "us", "federal-special", "United States Court of Federal Claims"),
    court("cit", "us", "federal-special", "United States Court of International Trade"),
    court("tax", "us", "federal-special", "United States Tax Court"),
    court("cavc", "us", "federal-special", "United States Court of Appeals for Veterans Claims"),
    court("jpml", "us", "federal-special", "Judicial Panel on Multidistrict Litigation"),
    court("fisc", "us", "federal-special", "Foreign Intelligence Surveillance Court"),
    court("bia", "us", "federal-special", "Board of Immigration Appeals"),
    court("armfor", "us", "military", "Court of Appeals for the Armed Forces"),
    court("acca", "us", "military", "Army Court of Criminal Appeals"),
    court("afcca", "us", "military", "Air Force Court of Criminal Appeals"),
    court("nmcca", "us", "military", "Navy-Marine Corps Court of Criminal Appeals"),
    court("cgcca", "us", "military", "U.S. Coast Guard Court of Criminal Appeals"),
    court("mc", "us", "military", "United States Court of Military Commission Review"),
    court("ala", "us-al", "state-supreme", "Supreme Court of Alabama"),
    court("alacivapp", "us-al", "state-appellate", "Court of Civil Appeals of Alabama"),
    court("alacrimapp", "us-al", "state-appellate", "Court of Criminal Appeals of Alabama"),
    court("alaag", "us-al", "state-attorney-general", "Alabama Attorney General"),
    court("alaska", "us-ak", "state-supreme", "Alaska Supreme Court"),
    court("alaskactapp", "us-ak", "state-appellate", "Court of Appeals of Alaska"),
    court("alaskaag", "us-ak", "state-attorney-general", "Alaska Supreme Court Attorney General"),
    court("ariz", "us-az", "state-supreme", "Arizona Supreme Court"),
    court("arizctapp", "us-az", "state-appellate", "Court of Appeals of Arizona"),
    court("arizonaag", "us-az", "state-attorney-general", "Arizona Supreme Court Attorney General"),
    court("ark", "us-ar", "state-supreme", "Supreme Court of Arkansas"),
    court("arkctapp", "us-ar", "state-appellate", "Court of Appeals of Arkansas"),
    court("arkag", "us-ar", "state-attorney-general", "Arkansas Attorney General"),
    court("cal", "us-ca", "state-supreme", "California Supreme Court"),
    court("calctapp", "us-ca", "state-appellate", "California Court of Appeal"),
    court("calag", "us-ca", "state-attorney-general", "California Supreme Court Attorney General"),
    court("colo", "us-co", "state-supreme", "Supreme Court of Colorado"),
    court("coloctapp", "us-co", "state-appellate", "Colorado Court of Appeals"),
    court("coloag", "us-co", "state-attorney-general", "Colorado Attorney General"),
    court("conn", "us-ct", "state-supreme", "Supreme Court of Connecticut"),
    court("connappct", "us-ct", "state-appellate", "Connecticut Appellate Court"),
    court("del", "us-de", "state-supreme", "Supreme Court of Delaware"),
    court("dc", "us-dc", "state-supreme", "District of Columbia Court of Appeals"),
    court("fla", "us-fl", "state-supreme", "Supreme Court of Florida"),
    court("fladistctapp", "us-fl", "state-appellate", "District Court of Appeal of Florida"),
    court("flaag", "us-fl", "state-attorney-general", "Florida Attorney General"),
    court("ga", "us-ga", "state-supreme", "Supreme Court of Georgia"),
    court("gactapp", "us-ga", "state-appellate", "Court of Appeals of Georgia"),
    court("haw", "us-hi", "state-supreme", "Hawaii Supreme Court"),
    court("hawapp", "us-hi", "state-appellate", "Hawaii Intermediate Court of Appeals"),
    court("idaho", "us-id", "state-supreme", "Idaho Supreme Court"),
    court("idahoctapp", "us-id", "state-appellate", "Idaho Court of Appeals"),
    court("ill", "us-il", "state-supreme", "Illinois Supreme Court"),
    court("illappct", "us-il", "state-appellate", "Appellate Court of Illinois"),
    court("ind", "us-in", "state-supreme", "Indiana Supreme Court"),
    court("indctapp", "us-in", "state-appellate", "Indiana Court of Appeals"),
    court("iowa", "us-ia", "state-supreme", "Supreme Court of Iowa"),
    court("iowactapp", "us-ia", "state-appellate", "Court of Appeals of Iowa"),
    court("kan", "us-ks", "state-supreme", "Supreme Court of Kansas"),
    court("kanctapp", "us-ks", "state-appellate", "Court of Appeals of Kansas"),
    court("kanag", "us-ks", "state-attorney-general", "Kansas Attorney General"),
    court("ky", "us-ky", "state-supreme", "Kentucky Supreme Court"),
    court("kyctapp", "us-ky", "state-appellate", "Court of Appeals of Kentucky"),
    court("la", "us-la", "state-supreme", "Supreme Court of Louisiana"),
    court("lactapp", "us-la", "state-appellate", "Louisiana Court of Appeal"),
    court("laag", "us-la", "state-attorney-general", "Louisiana Attorney General"),
    court("me", "us-me", "state-supreme", "Supreme Judicial Court of Maine"),
    court("md", "us-md", "state-supreme", "Court of Appeals of Maryland"),
    court("mdctspecapp", "us-md", "state-appellate", "Court of Special Appeals of Maryland"),
    court("mdag", "us-md", "state-attorney-general", "Maryland Attorney General"),
    court("mass", "us-ma", "state-supreme", "Massachusetts Supreme Judicial Court"),
    court("massappct", "us-ma", "state-appellate", "Massachusetts Appeals Court"),
    court("mich", "us-mi", "state-supreme", "Michigan Supreme Court"),
    court("michctapp", "us-mi", "state-appellate", "Michigan Court of Appeals"),
    court("minn", "us-mn", "state-supreme", "Supreme Court of Minnesota"),
    court("minnctapp", "us-mn", "state-appellate", "Court of Appeals of Minnesota"),
    court("minnag", "us-mn", "state-attorney-general", "Minnesota Attorney General"),
    court("miss", "us-ms", "state-supreme", "Mississippi Supreme Court"),
    court("missctapp", "us-ms", "state-appellate", "Court of Appeals of Mississippi"),
    court("mo", "us-mo", "state-supreme", "Supreme Court of Missouri"),
    court("moctapp", "us-mo", "state-appellate", "Missouri Court of Appeals"),
    court("moag", "us-mo", "state-attorney-general", "Missouri Attorney General"),
    court("mont", "us-mt", "state-supreme", "Montana Supreme Court"),
    court("montag", "us-mt", "state-attorney-general", "Montana Supreme Court Attorney General"),
    court("neb", "us-ne", "state-supreme", "Nebraska Supreme Court"),
    court("nebctapp", "us-ne", "state-appellate", "Nebraska Court of Appeals"),
    court("nebag", "us-ne", "state-attorney-general", "Nebraska Supreme Court Attorney General"),
    court("nev", "us-nv", "state-supreme", "Nevada Supreme Court"),
    court("nevapp", "us-nv", "state-appellate", "Court of Appeals of Nevada"),
    court("nh", "us-nh", "state-supreme", "Supreme Court of New Hampshire"),
    court("nj", "us-nj", "state-supreme", "Supreme Court of New Jersey"),
    court("njsuperctappdiv", "us-nj", "state-appellate", "New Jersey Superior Court Appellate Division"),
    court("nm", "us-nm", "state-supreme", "New Mexico Supreme Court"),
    court("nmctapp", "us-nm", "state-appellate", "New Mexico Court of Appeals"),
    court("ny", "us-ny", "state-supreme", "New York Court of Appeals"),
    court("nyappdiv", "us-ny", "state-appellate", "Appellate Division of the Supreme Court of the State of New York"),
    court("nyappterm", "us-ny", "state-appellate", "Appellate Terms of the Supreme Court of New York"),
    court("nyag", "us-ny", "state-attorney-general", "Appeals Attorney General"),
    court("nc", "us-nc", "state-supreme", "Supreme Court of North Carolina"),
    court("ncctapp", "us-nc", "state-appellate", "Court of Appeals of North Carolina"),
    court("nd", "us-nd", "state-supreme", "North Dakota Supreme Court"),
    court("ndctapp", "us-nd", "state-appellate", "North Dakota Court of Appeals"),
    court("ohio", "us-oh", "state-supreme", "Ohio Supreme Court"),
    court("ohioctapp", "us-oh", "state-appellate", "Ohio Court of Appeals"),
    court("ohioag", "us-oh", "state-attorney-general", "Ohio Supreme Court Attorney General"),
    court("okla", "us-ok", "state-supreme", "Supreme Court of Oklahoma"),
    court("oklacivapp", "us-ok", "state-appellate", "Court of Civil Appeals of Oklahoma"),
    court("oklacrimapp", "us-ok", "state-appellate", "Court of Criminal Appeals of Oklahoma"),
    court("oklaag", "us-ok", "state-attorney-general", "Oklahoma Attorney General"),
    court("or", "us-or", "state-supreme", "Oregon Supreme Court"),
    court("orctapp", "us-or", "state-appellate", "Court of Appeals of Oregon"),
    court("orag", "us-or", "state-attorney-general", "Oregon Supreme Court Attorney General"),
    court("pa", "us-pa", "state-supreme", "Supreme Court of Pennsylvania"),
    court("pasuperct", "us-pa", "state-appellate", "Superior Court of Pennsylvania"),
    court("pacommwct", "us-pa", "state-appellate", "Commonwealth Court of Pennsylvania"),
    court("ri", "us-ri", "state-supreme", "Supreme Court of Rhode Island"),
    court("sc", "us-sc", "state-supreme", "Supreme Court of South Carolina"),
    court("scctapp", "us-sc", "state-appellate", "Court of Appeals of South Carolina"),
    court("sd", "us-sd", "state-supreme", "South Dakota Supreme Court"),
    court("tenn", "us-tn", "state-supreme", "Tennessee Supreme Court"),
    court("tennctapp", "us-tn", "state-appellate", "Court of Appeals of Tennessee"),
    court("tenncrimapp", "us-tn", "state-appellate", "Court of Criminal Appeals of Tennessee"),
    court("tennag", "us-tn", "state-attorney-general", "Tennessee Supreme Court Attorney General"),
    court("tex", "us-tx", "state-supreme", "Texas Supreme Court"),
    court("texapp", "us-tx", "state-appellate", "Court of Appeals of Texas"),
    court("texcrimapp", "us-tx", "state-appellate", "Court of Criminal Appeals of Texas"),
    court("texag", "us-tx", "state-attorney-general", "Texas Supreme Court Attorney General"),
    court("utah", "us-ut", "state-supreme", "Utah Supreme Court"),
    court("utahctapp", "us-ut", "state-appellate", "Court of Appeals of Utah"),
    court("vt", "us-vt", "state-supreme", "Supreme Court of Vermont"),
    court("va", "us-va", "state-supreme", "Supreme Court of Virginia"),
    court("vactapp", "us-va", "state-appellate", "Court of Appeals of Virginia"),
    court("vaag", "us-va", "state-attorney-general", "Virginia Attorney General"),
    court("wash", "us-wa", "state-supreme", "Washington Supreme Court"),
    court("washctapp", "us-wa", "state-appellate", "Court of Appeals of Washington"),
    court("washag", "us-wa", "state-attorney-general", "Washington Supreme Court Attorney General"),
    court("wva", "us-wv", "state-supreme", "West Virginia Supreme Court"),
    court("wis", "us-wi", "state-supreme", "Wisconsin Supreme Court"),
    court("wisctapp", "us-wi", "state-appellate", "Court of Appeals of Wisconsin"),
    court("wisag", "us-wi", "state-attorney-general", "Wisconsin Supreme Court Attorney General"),
    court("wyo", "us-wy", "state-supreme", "Wyoming Supreme Court"),
    court("delch", "us-de", "state-trial", "Court of Chancery of Delaware"),
    court("delsuperct", "us-de", "state-trial", "Superior Court of Delaware"),
    court("nysupct", "us-ny", "state-trial", "New York Supreme Court"),
    court("calsuperct", "us-ca", "state-trial", "California Superior Court"),
    court("masssuperct", "us-ma", "state-trial", "Massachusetts Superior Court"),
    court("connsuperct", "us-ct", "state-trial", "Connecticut Superior Court"),
    court("vtsuperct", "us-vt", "state-trial", "Vermont Superior Court"),
    court("dcsuperct", "us-dc", "state-trial", "District of Columbia Superior Court"),
    court("njtaxct", "us-nj", "state-special", "New Jersey Tax Court"),
    court("ortc", "us-or", "state-special", "Oregon Tax Court"),
    court("nyfamct", "us-ny", "state-special", "New York Family Court"),
    court("nysurct", "us-ny", "state-special", "New York Surrogate's Court"),
    court("nycrimct", "us-ny", "state-special", "New York Criminal Court"),
    court("nycivct", "us-ny", "state-special", "Civil Court of the City of New York"),
    court("delfamct", "us-de", "state-special", "Delaware Family Court"),
    court("texreview", "us-tx", "state-special", "Texas Special Court of Review"),
    court("indtc", "us-in", "state-special", "Indiana Tax Court"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn the_table_is_consistent() {
        let ids: HashSet<&str> = COURTS.iter().map(|c| c.id).collect();
        assert_eq!(ids.len(), COURTS.len());
        for c in COURTS {
            assert!(court_type(c.kind).is_some(), "{c:?}");
            let federal = c.kind.starts_with("federal") || c.kind == "military";
            assert_eq!(c.jurisdiction == "us", federal, "{c:?}");
        }
        for t in COURT_TYPES {
            assert!(!courts_where(None, Some(t)).is_empty(), "{t}");
        }
    }

    #[test]
    fn filters_combine() {
        assert_eq!(
            courts_where(Some("us"), Some("federal-supreme")),
            ["scotus"]
        );
        assert_eq!(
            courts_where(Some("us-ca"), Some("state-appellate")),
            ["calctapp"]
        );
        assert!(courts_where(Some("us-ca"), Some("federal-supreme")).is_empty());
        assert_eq!(
            by_name("Supreme Court of the United States"),
            Some("scotus")
        );
    }
}
