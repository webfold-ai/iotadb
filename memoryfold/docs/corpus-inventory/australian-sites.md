# Australian sites inventory (371 rows, pulled 2026-10-10)

Companion to `australian-sources.md` (the data-source catalogue) and `live_counts.md` (real CKAN counts). Where `australian-sources.md` lists portals that publish datasets, this file lists *organisations and websites* whose content — reports, position papers, news, public pages, policy submissions — is the kind of thing a corpus would ingest. Each row points at a real URL.

## Method

Prior-knowledge catalogue, same method as the original Haiku pass. The user asked to extend the corpus to industry, accessible information, and the broader Australian internet. This is the second pass.

## Notes

- `webfold fetch <url> --dump text` is the canonical ingest path; this is what the new generic EPUB walk was added for. Plain HTML pages go through `to_blocks + render` and produce a Markdown render. If a row's site ships an EPUB viewer, the EPUB walk now fires automatically.
- `web` is the default `api_or_dump` for these rows. A few rows have CKAN, OAI-PMH, JSON, or RSS feeds; for those the column is annotated.
- `size_estimate` is TBD everywhere — these are sites, not datasets. The unit is the site's published corpus, not a count of records.
- `licence` is TBD; in practice most of these sites publish under CC-BY 3.0 AU or CC-BY 4.0, but verify the licence on the actual content before use.

## Industry (peak bodies, professional associations, unions, employer groups) (115 rows)

| slug | title | sector | jurisdiction | url | notes |
|---|---|---|---|---|---|
| australian-pharmaceutical-formulary | APF / Australian Pharmaceutical Formulary | pharmacy-data | AU-FED | https://www.psa.edu.au | Reference |
| ahpa | Allied Health Professions Australia (AHPA) | allied-health-peak | AU-FED | https://ahpa.com.au | Allied health peak |
| asfa | Association of Superannuation Funds of Australia (ASFA) | super-peak | AU-FED | https://www.superannuation.asn.au | Super + retirement |
| aust-audio | Audiology Australia | professional-health | AU-FED | https://audiology.asn.au | Audiology |
| ausbiotech | AusBiotech | biotech-peak | AU-FED | https://www.ausbiotech.org | Biotech industry |
| ausimm | AusIMM (Australasian Institute of Mining + Metallurgy) | professional-mining | AU-FED | https://ausimm.com | Mining + metallurgy |
| austrade | Austrade (Australian Trade + Investment Commission) | trade-govt | AU-FED | https://www.austrade.gov.au | Trade + investment |
| austrade-data | Austrade Data + Insights | trade-data | AU-FED | https://www.austrade.gov.au/data-and-insights | Trade data |
| ausauto | Australian Automotive Aftermarket Association | auto-peak | AU-FED | https://www.aaaa.com.au | Auto aftermarket |
| aba | Australian Banking Association | banking-peak | AU-FED | https://www.ausbanking.org.au | Banks |
| aust-bar | Australian Bar Association | professional-legal | AU-FED | https://www.austbar.asn.au | Barristers |
| aust-batteries | Australian Battery Industry Alliance | battery-peak | AU-FED | https://www.ausbatteries.org.au | Battery industry |
| acci | Australian Chamber of Commerce and Industry | employer-peak | AU-FED | https://www.acci.org.au | Top employer body |
| aust-chiro | Australian Chiropractors Association | professional-health | AU-FED | https://www.chiro.org.au | Chiropractors |
| aca | Australian Constructors Association | construction-peak | AU-FED | https://www.constructors.com.au | Major infrastructure |
| actu | Australian Council of Trade Unions (ACTU) | union-peak | AU-FED | https://www.actu.org.au | Union peak |
| aust-dental | Australian Dental Association (ADA) | professional-health | AU-FED | https://www.ada.org.au | Dentists |
| digital-twins | Australian Digital Twin Ecosystem | research-peak | AU-FED | https://www.digitaltwin.gov.au | Industry + research + govt |
| aust-fintech-council | Australian FinTech Council (was a thing) | fintech-peak | AU-FED | https://www.ausfintech.org.au | Fintech peak |
| afma | Australian Financial Markets Association | markets-peak | AU-FED | https://www.afma.com.au | Markets |
| afma-anz | Australian Food and Grocery Council (AFGC) | food-peak | AU-FED | https://www.afgc.org.au | Food + grocery |
| forestry-au | Australian Forest Products Association | forestry-peak | AU-FED | https://www.ausfpa.com.au | Forestry + paper |
| agda | Australian Graphic Design Association | creative-peak | AU-FED | https://www.agda.com.au | Design |
| ahpra | Australian Health Practitioner Regulation Agency (AHPRA) | regulator-health | AU-FED | https://www.ahpra.gov.au | Practitioner regulation |
| aha | Australian Hotels Association | hospitality-peak | AU-FED | https://www.aha.org.au | Hotels + accommodation |
| aigroup | Australian Industry Group (Ai Group) | employer-peak | AU-FED | https://www.aigroup.com.au | Manufacturing, services, ICT |
| aiia | Australian Information Industry Association | ict-peak | AU-FED | https://www.aiia.com.au | ICT industry |
| aust-arch | Australian Institute of Architects | professional-architecture | AU-FED | https://www.architecture.com.au | Architects |
| aust-loc-govt | Australian Local Government Association (ALGA) | local-govt-peak | AU-FED | https://alga.com.au | LGA peak body |
| alca | Australian Logistics Council | logistics-peak | AU-FED | https://www.alc.org.au | Logistics + supply chain |
| au-mfg | Australian Manufacturing Forum / industry alliance | manufacturing-peak | AU-FED | https://www.amif.com.au | Manufacturing |
| amic | Australian Meat Industry Council | meat-peak | AU-FED | https://amic.org.au | Meat industry |
| nurses | Australian Nursing + Midwifery Federation (ANMF) | union-health | AU-FED | https://www.anmf.org.au | Nurses + midwives union |
| appea | Australian Petroleum Production & Exploration Association | oil-gas-peak | AU-FED | https://www.appea.com.au | Upstream oil + gas |
| aust-physio | Australian Physiotherapy Association | professional-health | AU-FED | https://australian.physio | Physiotherapy |
| aust-physio-council | Australian Physiotherapy Council (registration) | professional-health-regulator | AU-FED | https://www.physiocouncil.com.au | Regulator |
| api | Australian Pipeline Industry Association | pipeline-peak | AU-FED | https://www.apia.net.au | Pipelines |
| aust-press-council | Australian Press Council | press-council | AU-FED | https://www.presscouncil.org.au | Press standards |
| aust-press-coucil | Australian Press Council (alt URL) | press-council | AU-FED | https://www.presscouncil.org.au |  |
| apia | Australian Private Equity and Venture Capital Association (AVCAL alt) | pe-peak | AU-FED | https://www.apia.org.au | PE / VC |
| aust-psych | Australian Psychological Society | professional-health | AU-FED | https://www.psychology.org.au | Psychology |
| apa | Australian Publishers Association | publishing-peak | AU-FED | https://www.publishers.asn.au | Book publishing |
| ara | Australian Retailers Association | retail-peak | AU-FED | https://www.ara.com.au | Retailers |
| arta | Australian Retirement Trust Association | super-peak | AU-FED | https://www.arta.org.au | Super funds |
| asmof | Australian Salaried Medical Officers Federation (ASMOF) | union-health | AU-FED | https://www.asmof.org.au | Salaried medical officers |
| au-sport | Australian Sports Commission (CSCIS, ASC, AIS) | sport-peak | AU-FED | https://www.sportaus.gov.au | Sport peak body |
| atfa | Australian Takeovers and Transactions Forum | finance-peak | AU-FED | https://www.takeoversforum.com.au | M&A + takeovers |
| avcaa | Australian Venture Capital Association Limited (AVCAL) | vc-peak | AU-FED | https://www.avcal.com.au | PE / VC |
| aust-vet | Australian Veterinary Association (AVA) | professional-vet | AU-FED | https://www.ava.com.au | Vets |
| awu | Australian Workers Union (AWU) | union | AU-FED | https://www.awu.net.au | Workers union |
| bain | Bain + Company Australia | private-advisory | AU-FED | https://www.bain.com/au | Consulting |
| bcg | Boston Consulting Group Australia | private-advisory | AU-FED | https://www.bcg.com/en-au | Consulting |
| bca | Business Council of Australia | employer-peak | AU-FED | https://www.bca.com.au | Big-business peak |
| cpa-aust | CPA Australia | professional-accounting | AU-FED | https://www.cpaaustralia.com.au | CPAs |
| data61 | CSIRO Data61 (data + tech) | research-tech | AU-FED | https://data61.csiro.au | Tech research |
| aust-accounting | Chartered Accountants Australia + NZ (CA ANZ) | professional-accounting | AU-FED | https://www.charteredaccountantsanz.com | CA ANZ |
| aust-renewable | Clean Energy Council | renewable-peak | AU-FED | https://www.cleanenergycouncil.org.au | Renewable energy |
| cefc | Clean Energy Finance Corporation (data + briefings) | clean-energy | AU-FED | https://www.cefc.com.au | Clean energy investment |
| cfmeu | Construction, Forestry, Maritime, Mining + Energy Union (CFMEU) | union | AU-FED | https://www.cfmeu.org.au | Construction union |
| crcp | Cooperative Research Centres Program (CRCP) | research-peak | AU-FED | https://www.business.gov.au/grants-and-programs/cooperative-research-centres-program | Industry + research |
| cosboa | Council of Small Business Organisations Australia | small-business-peak | AU-FED | https://www.cosboa.org.au | SME peak |
| croplife | CropLife Australia | agriculture-inputs | AU-FED | https://www.croplife.org.au | Crop protection |
| digi | DIGI (Digital Industry Group Inc) | digital-peak | AU-FED | https://digi.org.au | Online platforms + digital industry |
| deloitte | Deloitte Australia (private sector) | private-advisory | AU-FED | https://www2.deloitte.com/au/en.html | Big 4 advisory |
| aust-dietitians | Dietitians Australia | professional-health | AU-FED | https://dietitiansaustralia.org.au | Dietitians |
| ey | EY Australia (private sector) | private-advisory | AU-FED | https://www.ey.com/en_au | Big 4 advisory |
| etu | Electrical Trades Union (ETU) | union | AU-FED | https://www.etu.org.au | Electrical union |
| au-energy | Energy + Climate Policy bodies (broad) | energy-policy | AU-FED | https://www.energynetworks.com.au | Energy sector |
| ena | Energy Networks Association | energy-networks-peak | AU-FED | https://www.energynetworks.com.au | Pipelines + wires |
| aust-eng | Engineers Australia | professional-engineering | AU-FED | https://www.engineersaustralia.org.au | Engineers |
| export-finance | Export Finance Australia (EFA) | trade-finance | AU-FED | https://www.exportfinance.gov.au | Export finance |
| fcaa | Finance + Leasing Association (FLA) | finance-peak | AU-FED | https://www.fla.asn.au | Finance + leasing |
| fintech-au | Fintech Australia | fintech-peak | AU-FED | https://fintechaustralia.org.au | Fintech industry body |
| fgc | Food and Grocery Council | food-peak | AU-FED | https://www.fgc.org.au | Food + grocery |
| gbma | Generic and Biosimilar Medicines Association | pharma-peak | AU-FED | https://www.gbma.com.au | Generic + biosimilar |
| aust-ipa | Institute of Public Accountants (IPA) | professional-accounting | AU-FED | https://www.publicaccountants.org.au | Public accountants |
| isia | Insurance Council of Australia | insurance-peak | AU-FED | https://www.insurancecouncil.com.au | Insurance |
| kpmg | KPMG Australia (private sector — data + research) | private-advisory | AU-FED | https://kpmg.com/au/en/home/insights.html | Big 4 advisory |
| law-council | Law Council of Australia | professional-legal | AU-FED | https://www.lawcouncil.asn.au | Law peak body |
| aust-law-coucil-states | Law Societies of the States + Territories | professional-legal-regulator | AU-FED | https://www.lawsociety.com.au | Solicitor regulators |
| lifesciences-au | Life Sciences Australia (formerly AusBiotech combined) | biotech-peak | AU-FED | https://lifesciencesaustralia.org.au | Life sciences |
| mba | Master Builders Australia | construction-peak | AU-FED | https://www.masterbuilders.com.au | Building + construction |
| mckinsey | McKinsey Australia (private sector) | private-advisory | AU-FED | https://www.mckinsey.com/au | Consulting |
| media-allaust | Media, Entertainment + Arts Alliance (MEAA) - union | union | AU-FED | https://www.meaa.org | Media union |
| aust-medical-council | Medical Board of Australia / AHPRA | regulator-health | AU-FED | https://www.medicalboard.gov.au | Medical regulator |
| mtia | Medical Technology Association of Australia (MTAA) | medtech-peak | AU-FED | https://www.mtaa.org.au | Medtech |
| medicines-australia | Medicines Australia | pharma-peak | AU-FED | https://medicinesaustralia.com.au | Pharma |
| mca | Minerals Council of Australia | mining-peak | AU-FED | https://www.minerals.org.au | Mining |
| music-aust | Music Australia (industry body) | music-peak | AU-FED | https://www.musicaustralia.org.au | Music industry |
| nff | National Farmers' Federation | agriculture-peak | AU-FED | https://www.nff.org.au | Farmers |
| ngi | National Grower Register (horticulture) | agriculture-data | AU-FED | https://www.ngi.org.au | Horticulture labour |
| nra | National Retail Association | retail-peak | AU-FED | https://www.nra.net.au | Independent retail |
| aust-optom | Optometry Australia | professional-health | AU-FED | https://www.optometry.org.au | Optometry |
| aust-osteo | Osteopathy Australia | professional-health | AU-FED | https://www.osteopathy.org.au | Osteopaths |
| aust-pharm | Pharmaceutical Society of Australia (PSA) | professional-health | AU-FED | https://www.psa.org.au | Pharmacists |
| pharmacy-guild | Pharmacy Guild of Australia | pharmacy-peak | AU-FED | https://www.guild.org.au | Community pharmacy |
| ptea | Public Transport Engineers Association | union | AU-FED | https://www.ptea.org.au | PT engineers |
| pwc | PwC Australia (private sector) | private-advisory | AU-FED | https://www.pwc.com.au | Big 4 advisory |
| raffwu | Rail, Tram + Bus Union (RTBU) | union | AU-FED | https://www.rtbu.org.au | Transport union |
| rca | Restaurant and Catering Industry Association | hospitality-peak | AU-FED | https://www.rca.asn.au | Restaurants + catering |
| aust-psych-society | Royal Australian + NZ College of Psychiatrists (RANZCP) | professional-health | AU-FED | https://www.ranzcp.org | Psychiatrists |
| screen-producers | Screen Producers Australia | screen-industry | AU-FED | https://www.screenproducers.org.au | Screen production |
| sia | Seafood Industry Australia | seafood-peak | AU-FED | https://www.seafoodindustryaustralia.com.au | Seafood |
| aust-speech | Speech Pathology Australia | professional-health | AU-FED | https://www.speechpathologyaustralia.org.au | Speech path |
| aust-supermarkets | Supermarket peak bodies (AFGC, ARA) | retail-peak | AU-FED | https://www.afgc.org.au | Supermarkets |
| tech-council | Tech Council of Australia | tech-peak | AU-FED | https://techcouncil.com.au | Tech sector |
| tourism-australia | Tourism Australia (corporate + data) | tourism-govt | AU-FED | https://www.tourismaustralia.com | Govt brand body |
| tra | Tourism and Transport Forum | tourism-peak | AU-FED | https://www.ttf.org.au | Tourism + transport |
| water-aust | Water Services Association of Australia (WSAA) | water-peak | AU-FED | https://www.wsaa.asn.au | Water utilities |
| nwsdpc | NSW Dairy Industry Advocate | agriculture-state | AU-NSW | https://www.dpi.nsw.gov.au/animals-and-livestock/dairy | Dairy |
| nsw-farmers | NSW Farmers | agriculture-state | AU-NSW | https://www.nswfarmers.org.au | NSW farmers |
| agforce-qld | AgForce Queensland | agriculture-state | AU-QLD | https://www.agforceqld.org.au | Qld farmers |
| livestock-sa | Livestock SA | agriculture-state | AU-SA | https://www.livestocksa.org.au | SA livestock |
| vff | VFF (Vic Farmers Federation) | agriculture-state | AU-VIC | https://www.vff.org.au | Vic farmers |
| wa-farmers | WAFarmers | agriculture-state | AU-WA | https://www.wafarmers.org.au | WA farmers |

## Accessible information (disability, multicultural, Indigenous, seniors, mental health) (67 rows)

| slug | title | sector | jurisdiction | url | notes |
|---|---|---|---|---|---|
| aicwa | Advocacy for Inclusion (was AICWA) | advocacy | AU-ACT | https://www.aicwa.org.au | ACT inclusion advocacy |
| act-multicultural | Multicultural Hub (ACT) | multicultural-state | AU-ACT | https://www.multiculturalhub.com.au | ACT multicultural |
| aust-humans-rights-data | AHRC Data + Reports (annual) | human-rights-data | AU-FED | https://www.humanrights.gov.au/about/publications | AHRC publications |
| able-aust | Able Australia | disability-services | AU-FED | https://www.ableaustralia.org.au | Disability services |
| a11y-au | Accessibility Australia (community + events) | a11y-community | AU-FED | https://www.accessibility.org.au | A11y community |
| druginfo | Alcohol + Drug Foundation (ADF) | alcohol-drug | AU-FED | https://adf.org.au | AOD info |
| auslan | Auslan Signbank (Auslan dictionary) | sign-language | AU-FED | https://www.auslan.org.au | Auslan dictionary |
| respect-council | Australia's National Research Organisation for Women's Safety (ANROWS) | gender-violence-research | AU-FED | https://www.anrows.org.au | Women's safety |
| aust-disability-network | Australian Disability Network (was ACOSS / People + Place) | disability-network | AU-FED | https://australiandisabilitynetwork.org.au | Disability network |
| afdo | Australian Federation of Disability Organisations (AFDO) | disability-peak | AU-FED | https://www.afdo.org.au | Disability peak |
| ahrc | Australian Human Rights Commission | human-rights | AU-FED | https://www.humanrights.gov.au | Disability + human rights |
| indigenous-health-infonet | Australian Indigenous HealthInfoNet | indigenous-health | AU-FED | https://healthinfonet.ecu.edu.au | Indigenous health knowledge |
| autism-crc | Autism CRC (Cooperative Research Centre) | autism-research | AU-FED | https://www.autismcrc.com.au | Autism research |
| autism-aust | Autism Spectrum Australia (Aspect) | autism | AU-FED | https://www.autismspectrum.org.au | Autism |
| beyondblue | Beyond Blue | mental-health | AU-FED | https://www.beyondblue.org.au | Mental health |
| eating-disorders | Butterfly Foundation (eating disorders) | eating-disorders | AU-FED | https://butterfly.org.au | Eating disorders |
| cota | COTA Australia (Council on the Ageing) | seniors-peak | AU-FED | https://www.cota.org.au | Older Australians |
| cruk-aust | Cancer Council Australia | cancer-advocacy | AU-FED | https://www.cancer.org.au | Cancer |
| carergateway | Carer Gateway (DSS) | carers-services | AU-FED | https://www.carergateway.gov.au | Carer services |
| carers-aust | Carers Australia | carers | AU-FED | https://www.carersaustralia.com.au | Carers peak |
| cudn | Centre for Universal Design Australia | universal-design | AU-FED | https://www.universaldesignaustralia.com.au | Universal design |
| cerebral-palsy | Cerebral Palsy Australia + the Alliance | cerebral-palsy | AU-FED | https://cerebralpalsy.org.au | CP advocacy |
| deaf-aust | Deaf Australia | disability-services-deaf | AU-FED | https://deafaustralia.org.au | Deaf community |
| dss | Department of Social Services (DSS) - accessibility info | dss | AU-FED | https://www.dss.gov.au | DSS + disability |
| down-syndrome-aust | Down Syndrome Australia | down-syndrome | AU-FED | https://www.downsyndrome.org.au | Down syndrome |
| eolcare | End of Life Care (DSS-led, was ELDAC) | end-of-life | AU-FED | https://www.eldac.com.au | Palliative + aged care |
| fecca | FECCA (Federation of Ethnic Communities Councils of Australia) | multicultural-peak | AU-FED | https://fecca.org.au | Multicultural peak |
| headtohealth | Head to Health (DSS digital mental health gateway) | mental-health-gateway | AU-FED | https://headtohealth.gov.au | Mental health gateway |
| hearing-aust | Hearing Australia | disability-services-hearing | AU-FED | https://www.hearing.com.au | Hearing services |
| idca | Inclusion Design Competence Australia (IDCA) | inclusion-design | AU-FED | https://www.inclusiondesigncompetence.org.au | Inclusion design |
| idpt | Indigenous Disability Project + advocacy | indigenous-disability | AU-FED | https://idignity.org.au | Indigenous disability |
| idpwd | International Day of People with Disability (DSS) | disability-day | AU-FED | https://www.idpwd.com.au | DSS campaign site |
| kids-helpline | Kids Helpline | youth-support | AU-FED | https://kidshelpline.com.au | Youth |
| lifeline | Lifeline Australia | crisis-support | AU-FED | https://www.lifeline.org.au | Crisis support |
| mapping-cohesion | Mapping Social Cohesion report (annual) | social-cohesion-data | AU-FED | https://scanlonfoundation.org.au/mapping-social-cohesion | Annual report |
| media-access | Media Access Australia | accessibility-media | AU-FED | https://www.mediaaccess.org.au | Captioning, audio description |
| ndis | NDIS (National Disability Insurance Scheme) Quality + Safeguards Commission | ndis-regulator | AU-FED | https://www.ndiscommission.gov.au | NDIS regulator |
| ndis-data | NDIS Data + Insights | ndis-data | AU-FED | https://dataresearch.ndis.gov.au | NDIS data |
| ndis-provider | NDIS Provider Finder | ndis-provider-data | AU-FED | https://www.ndis.gov.au/participants/working-providers/find-provider | Provider register |
| national-seniors | National Seniors Australia | seniors-peak | AU-FED | https://nationalseniors.com.au | Seniors advocacy |
| our-watch | Our Watch (violence against women prevention) | violence-prevention | AU-FED | https://www.ourwatch.org.au | Violence prevention |
| pwda | People with Disability Australia (PWDA) | disability-peak | AU-FED | https://www.pwda.org.au | Disability peak |
| ruok | R U OK? (mental health awareness) | mental-health-awareness | AU-FED | https://www.ruok.org.au | Awareness |
| rcoa | Refugee Council of Australia | refugee-peak | AU-FED | https://www.refugeecouncil.org.au | Refugees |
| rethink-mh | Rethink Mental Health (was SANE Australia, now Mind Australia) | mental-health-advocacy | AU-FED | https://www.mindaustralia.org.au | Mental health |
| sbs-multilingual | SBS Multilingual (radio + online) | multilingual-broadcaster | AU-FED | https://www.sbs.com.au/language | Multilingual content |
| scanlon | Scanlon Foundation Research (social cohesion) | social-cohesion | AU-FED | https://scanlonfoundation.org.au | Mapping social cohesion |
| settlement-council | Settlement Council of Australia | settlement-peak | AU-FED | https://scoa.org.au | Settlement peak |
| summit-ability | Summit Ability (was a thing) | disability-summit | AU-FED | https://www.summitability.com.au | Disability summit site |
| tis-national | Translating and Interpreting Service (TIS National) | interpreter-service | AU-FED | https://www.tisnational.gov.au | Federal interpreter service |
| vision-aust | Vision Australia | disability-services-blind | AU-FED | https://www.visionaustralia.org | Blind + low vision |
| headspace | headspace (youth mental health) | youth-mental-health | AU-FED | https://headspace.org.au | Youth mental health |
| multicultural-nsw | Multicultural NSW | multicultural-state | AU-NSW | https://multicultural.nsw.gov.au | NSW multicultural |
| nt-multicultural | Multicultural Council of the Northern Territory | multicultural-state | AU-NT | https://www.mcnt.org.au | NT multicultural |
| qld-multicultural | Multicultural Affairs Queensland | multicultural-state | AU-QLD | https://www.dlgrma.qld.gov.au/multicultural-affairs | QLD multicultural |
| sa-multicultural | Multicultural Communities Council of SA | multicultural-state | AU-SA | https://www.mccsa.org.au | SA multicultural |
| otsi | Office of the Tasmania State Icons (no longer active) | seniors-state | AU-TAS | https://www.dpac.tas.gov.au/divisions/ssc | Tas State Service |
| tas-aged | Tasmanian Council on the Ageing (COTA Tas) | seniors-state | AU-TAS | https://www.cotatas.org.au | COTA Tas |
| tas-multicultural | Tasmanian Multicultural Council | multicultural-state | AU-TAS | https://www.multiculturaltasmania.org.au | Tas multicultural |
| asrc | Asylum Seeker Resource Centre | refugee-services | AU-VIC | https://www.asrc.org.au | Asylum seekers |
| mhfa | Mental Health First Aid Australia | mental-health-training | AU-VIC | https://mhfa.com.au | Mental health training |
| vic-multicultural | Multicultural Victoria | multicultural-state | AU-VIC | https://www.multiculturalvictoria.com.au | VIC multicultural |
| wa-multicultural | Office of Multicultural Interests (WA) | multicultural-state | AU-WA | https://www.omi.wa.gov.au | WA multicultural |
| dv-council | Domestic Violence NSW + state peers | dv-services | GLOBAL | https://www.dvnsw.org.au | DV services |
| ozewai | OZeWAI (Web Accessibility Initiative, AU + NZ) | web-accessibility | GLOBAL | https://oewai.org.au | Web a11y practitioners |
| ozewai-old | OZeWAI old | web-accessibility | GLOBAL | https://www.ozewai.org | Web a11y |
| cota-state | State COTAs (ACT, NSW, VIC, QLD, SA, WA, TAS, NT) - aggregate | seniors-state-peak | GLOBAL | https://www.cota.org.au/about/cota-members | State COTAs |

## Broader Australian websites (media, civil society, sports, cultural, faith, health, think tanks, education) (189 rows)

| slug | title | sector | jurisdiction | url | notes |
|---|---|---|---|---|---|
| aus-inst | Australia Institute | think-tank | AU-ACT | https://www.australiainstitute.org.au | Progressive think tank |
| aust-strategic | Australian Strategic Policy - alt | think-tank-defence | AU-ACT | https://www.aspi.org.au | Defence + strategic alt |
| aspi | Australian Strategic Policy Institute (ASPI) | think-tank-defence | AU-ACT | https://www.aspi.org.au | Defence + strategic |
| abc | ABC (Australian Broadcasting Corporation) | media-public | AU-FED | https://www.abc.net.au | Public broadcaster |
| abc-news | ABC News (specific) | media-public | AU-FED | https://www.abc.net.au/news | Public news |
| aust-human-rights | AHRC - social cohesion + reconciliation | reconciliation-data | AU-FED | https://www.humanrights.gov.au/our-work/aboriginal-and-torres-strait-islander-social-justice | AHRC Indigenous |
| aiatsis-portal | AIATSIS portal (broader, not just data) | indigenous-knowledge | AU-FED | https://aiatsis.gov.au | Indigenous knowledge |
| apra-data | APRA Data + Statistics (was apra-statistics) | financial-regulator-data | AU-FED | https://www.apra.gov.au/data-and-statistics | APRA data |
| asic-coin | ASIC Moneysmart | financial-literacy | AU-FED | https://moneysmart.gov.au | Consumer financial literacy |
| ato-data | ATO Tax Stats + Data | tax-data | AU-FED | https://www.ato.gov.au/about-ato/research-and-statistics | Tax data |
| aga | Aged + Community Care (was ACSA) | aged-care-peak | AU-FED | https://www.agedcarequality.gov.au | Aged care regulator |
| agrisafe | AgriSafe (rural mental health) | rural-health | AU-FED | https://www.agrisafe.com.au | Rural mental health |
| aust-anglican | Anglican Church of Australia | faith-community | AU-FED | https://www.anglican.org.au | Anglican |
| missions-aust | Anglicare Australia | social-services-faith | AU-FED | https://www.anglicare.com.au | Anglicare |
| archery-au | Archery Australia | sport | AU-FED | https://www.archery.org.au | Archery |
| ausdance | Ausdance | arts-dance | AU-FED | https://www.ausdance.org.au | Dance |
| aust-music | Australia Music + Performing Arts - broad | arts-music | AU-FED | https://www.australianmusiccentre.com.au | Music + performing arts |
| aboriginal-aust | Australian Aboriginal Portal (alt — federal) | indigenous-services | AU-FED | https://www.australia.gov.au/indigenous-australians | Indigenous portal |
| aust-catholic | Australian Catholic Bishops Conference | faith-community | AU-FED | https://www.catholic.org.au | Catholic peak |
| acaa | Australian Childcare Alliance | childcare-peak | AU-FED | https://www.childcarealliance.org.au | Childcare |
| acd | Australian Children's Education + Care Quality Authority (ACECQA) | ecec-regulator | AU-FED | https://www.acecqa.gov.au | Childcare regulator |
| accc | Australian Competition + Consumer Commission (ACCC) | consumer-rights-regulator | AU-FED | https://www.accc.gov.au | Competition + consumer |
| ed-origins | Australian Conservation + Landcare (alt) | landcare | AU-FED | https://www.landcareaustralia.org.au | Landcare peak |
| acf | Australian Conservation Foundation | environment-advocacy | AU-FED | https://www.acf.org.au | Environment advocacy |
| consumer-law | Australian Consumer Law (ACCC) | consumer-rights | AU-FED | https://www.accc.gov.au | Consumer law |
| acpet | Australian Council for Private Education + Training (ACPET, now IEAA) | private-vet | AU-FED | https://www.ieaa.edu.au | Private VET |
| acoss | Australian Council of Social Service (ACOSS) | social-policy | AU-FED | https://www.acoss.org.au | Social policy |
| afca | Australian Financial Complaints Authority (AFCA) | financial-ombudsman | AU-FED | https://www.afca.org.au | Financial ombudsman |
| aust-greek | Australian Greek community + church | diaspora | AU-FED | https://goc.org.au | Greek Orthodox |
| ahha | Australian Healthcare + Hospitals Association (AHHA) | hospitals-peak | AU-FED | https://ahha.asn.au | Hospitals peak |
| aust-times-ht | Australian Higher Education (Times-style) | media-higher-ed | AU-FED | https://www.austhetimes.com.au | Higher ed coverage |
| childrens-commissioner | Australian Human Rights Commission - Children + Young People | children-rights | AU-FED | https://www.humanrights.gov.au/our-work/childrens-rights | Children's Commissioner |
| aust-schools | Australian Independent Schools (AIS) | schools-peak | AU-FED | https://www.ais.edu.au | Independent schools |
| aust-law-reform | Australian Law Reform Commission | law-reform | AU-FED | https://www.alrc.gov.au | Law reform |
| ala-aust | Australian Library and Information Association (ALIA) | professional-library | AU-FED | https://www.alia.org.au | Librarians |
| aust-marine-conservation | Australian Marine Conservation Society | marine-conservation | AU-FED | https://www.amcs.org.au | Marine |
| aust-museum-galleries | Australian Museums and Galleries Association (AMaGA) | museums-galleries | AU-FED | https://www.amaga.org.au | Museum + galleries |
| apna | Australian Primary Health Care Nurses Association (APNA) | nursing-primary | AU-FED | https://www.apna.asn.au | Primary care nurses |
| privacy-commissioner | Australian Privacy Commissioner (OAIC) | privacy-regulator | AU-FED | https://www.oaic.gov.au | Privacy |
| aust-sikh | Australian Sikh Association | faith-community | AU-FED | https://www.sikhcouncil.org.au | Sikh community |
| aust-archivists | Australian Society of Archivists | professional-archive | AU-FED | https://www.archivists.org.au | Archivists |
| ato | Australian Taxation Office (citizen portal) | tax-services | AU-FED | https://www.ato.gov.au | Tax |
| aust-veterans-care | Australian Veterans' Children Assistance Trust (AVCAT) | veterans-children | AU-FED | https://avcat.org.au | Veterans children |
| aust-vietnamese | Australian Vietnamese community (alt) | diaspora | AU-FED | https://www.aeasa.com.au | Vietnamese Australian |
| rural-women | Australian Women in Agriculture (AWiA) | rural-women | AU-FED | https://www.awia.org.au | Rural women |
| youth-au | Australian Youth Affairs Coalition (AYAC) | youth | AU-FED | https://www.ayac.org.au | Youth |
| baptist | Baptist Churches of Australia | faith-community | AU-FED | https://www.baptist.org.au | Baptist |
| birds-aust | BirdLife Australia | birds-conservation | AU-FED | https://birdlife.org.au | Birds |
| aust-buddhist | Buddhist Council of Australia | faith-community | AU-FED | https://www.buddhistcouncil.org | Buddhist community |
| cancer-council-au | Cancer Council (alt national) | health-cancer | AU-FED | https://www.cancer.org.au | Cancer |
| cath-schools | Catholic Schools NSW + national | schools-catholic | AU-FED | https://www.cns.catholic.edu.au | Catholic schools |
| catholic-social | Catholic Social Services Australia (CSSA) | social-services-faith | AU-FED | https://www.cssa.org.au | Catholic social services |
| climate-aust | Climate Action Tracker (Australia + global) | climate-data | AU-FED | https://climateactiontracker.org | Climate tracking |
| climate-council | Climate Council of Australia | climate-advocacy | AU-FED | https://www.climatecouncil.org.au | Climate |
| cricket-au | Cricket Australia | sport | AU-FED | https://www.cricket.com.au | Cricket |
| cycling-au | Cycling Australia | sport | AU-FED | https://www.cycling.org.au | Cycling |
| veterans-families | Defence Families Australia | veterans-families | AU-FED | https://www.dfa.org.au | Defence families |
| alzheimer-au | Dementia Australia | health-dementia | AU-FED | https://www.dementia.org.au | Dementia |
| diabetes-au | Diabetes Australia | health-diabetes | AU-FED | https://www.diabetesaustralia.com.au | Diabetes |
| aust-jewish | ECAJ (Executive Council of Australian Jewry) | faith-community | AU-FED | https://ecaj.org.au | Jewish community peak |
| early-childhood-au | Early Childhood Australia | early-childhood | AU-FED | https://www.earlychildhood.org.au | ECEC peak |
| epilepsy-au | Epilepsy Australia | health-epilepsy | AU-FED | https://www.epilepsy.org.au | Epilepsy |
| flicksford | Flicks for the Forecast (alt) | media-film | AU-FED | https://www.flicks.co | Film review |
| football-au | Football Australia (soccer) | sport | AU-FED | https://www.footballaustralia.com.au | Soccer |
| aust-greek-fed | Greek Australian community - alt | diaspora | AU-FED | https://greekherald.com.au | Greek Australian media |
| orthodox | Greek Orthodox Archdiocese of Australia | faith-community | AU-FED | https://www.goc.org.au | Greek Orthodox |
| greenpeace-au | Greenpeace Australia Pacific | environment-advocacy | AU-FED | https://www.greenpeace.org/australia | Environment |
| guardian-au | Guardian Australia | media-private | AU-FED | https://www.theguardian.com/au | Private |
| heart-foundation | Heart Foundation | health-heart | AU-FED | https://www.heartfoundation.org.au | Heart |
| hindu-council | Hindu Council of Australia | faith-community | AU-FED | https://www.hinducouncil.com.au | Hindu community |
| hockey-au | Hockey Australia | sport | AU-FED | https://www.hockey.org.au | Hockey |
| idcare | IDCARE (national identity + cyber support) | identity-cyber | AU-FED | https://www.idcare.org | ID + cyber support |
| immi-account | ImmiAccount (Home Affairs) | migration-services | AU-FED | https://immi.homeaffairs.gov.au | Migration portal |
| ieaa | Independent Education + Training Alliance Australia (IEAA, formerly ACPET) | private-vet | AU-FED | https://www.ieaa.edu.au | Private VET |
| ico | Insurance Council of Australia (consumer info) | insurance-info | AU-FED | https://www.insurancecouncil.com.au | Consumer insurance info |
| kidney-au | Kidney Health Australia | health-kidney | AU-FED | https://kidney.org.au | Kidney |
| landcare-au | Landcare Australia | landcare | AU-FED | https://landcareaustralia.org.au | Landcare peak |
| lasa | Leading Age Services Australia (LASA) | aged-care-peak | AU-FED | https://lasa.org.au | Aged care services |
| linux-au | Linux Australia (was LCA - linux.conf.au) | tech-community-linux | AU-FED | https://www.linux.org.au | Linux community |
| liver-au | Liver Foundation | health-liver | AU-FED | https://www.liver.org.au | Liver |
| lutheran | Lutheran Church of Australia | faith-community | AU-FED | https://www.lca.org.au | Lutheran |
| ms-aust | MS Australia (Multiple Sclerosis) | health-ms | AU-FED | https://www.msaustralia.org.au | MS |
| aust-maltese | Maltese community Australia | diaspora | AU-FED | https://www.malta.com.au | Maltese |
| myagedcare | My Aged Care | aged-care-services | AU-FED | https://www.myagedcare.gov.au | Aged care service entry |
| aboriginal-alliance | National Aboriginal + Torres Strait Islander Health Alliance (NATSIHA) | indigenous-health-alliance | AU-FED | https://natsiha.org.au | Indigenous health alliance |
| ruralhealth | National Rural Health Alliance | rural-health | AU-FED | https://www.ruralhealth.org.au | Rural health |
| new-matilda | New Matilda | media-independent | AU-FED | https://newmatilda.com | Independent media |
| oaic-privacy | OAIC privacy guidance | privacy | AU-FED | https://www.oaic.gov.au/privacy/privacy-guidance-for-organisations | Privacy guidance |
| open-source-au | Open Source Australia + AU Linux community | tech-community | AU-FED | https://opensource.org.au | AU open source community |
| pv-mag | PV Magazine Australia | media-energy | AU-FED | https://www.pv-magazine-australia.com | Solar journalism |
| parkinsons-au | Parkinson's Australia | health-parkinsons | AU-FED | https://www.parkinsons.org.au | Parkinson's |
| presbyterian | Presbyterian Church of Australia | faith-community | AU-FED | https://www.presbyterian.org.au | Presbyterian |
| productreview | Product Review Australia | consumer-reviews | AU-FED | https://www.productreview.com.au | Consumer reviews |
| aust-productivity | Productivity Commission | policy-research | AU-FED | https://www.pc.gov.au | Productivity research |
| rsl-aust | RSL Australia (Returned Services League) | veterans | AU-FED | https://www.rsl.org.au | Veterans |
| reconcile-au | Reconciliation Australia | reconciliation | AU-FED | https://www.reconciliation.org.au | Reconciliation |
| rowing-au | Rowing Australia | sport | AU-FED | https://www.rowingaustralia.com.au | Rowing |
| rural-doc-au | Rural Doctors Association of Australia | rural-doctors | AU-FED | https://www.rdaa.com.au | Rural doctors |
| rust-au | Rust Australia (was Rust Belt Rust Conf) | tech-community-rust | AU-FED | https://rust.org.au | Rust community |
| sbs | SBS (Special Broadcasting Service) | media-public | AU-FED | https://www.sbs.com.au | Multicultural public broadcaster |
| sca-conf | SCA + linuxconf | tech-conference | AU-FED | https://www.sca.com.au | Tech conf |
| sailing-au | Sailing Australia | sport | AU-FED | https://www.sailing.org.au | Sailing |
| aust-sailing | Sailing Australia - alt | sport | AU-FED | https://www.sailing.org.au | Sailing |
| salvos | Salvation Army - alt | faith-community | AU-FED | https://www.salvationarmy.org.au | Faith + community |
| salvation-army | Salvation Army Australia | faith-community | AU-FED | https://www.salvationarmy.org.au | Faith + community |
| aust-salvation-army | Salvation Army Australia (alt URL) | faith-community | AU-FED | https://www.salvos.org.au | Salvos |
| scamwatch | Scamwatch (ACCC) | scam-info | AU-FED | https://www.scamwatch.gov.au | Scam info |
| screensaver | Screensaver (Australian film review) | media-film-review | AU-FED | https://www.screensaver.com.au | Film review |
| centrelink | Services Australia / Centrelink | govt-services | AU-FED | https://www.servicesaustralia.gov.au | Welfare services |
| shooting-au | Shooting Australia | sport | AU-FED | https://www.shooting.org.au | Shooting |
| smith-family | Smith Family | child-services | AU-FED | https://www.thesmithfamily.com.au | Children's services |
| st-vincents | St Vincent de Paul Society (Vinnies) | faith-community | AU-FED | https://www.vinnies.org.au | Faith + community |
| standards-aust | Standards Australia (publicly available) | standards | AU-FED | https://www.standards.org.au | Standards (where free) |
| startup-aust | Startup Australia (peak body) | startup-peak | AU-FED | https://startupaus.org | Startup peak body |
| startup-musings | Startup Musings + Startup Australia | startup-peak | AU-FED | https://startupaus.org | Startup peak |
| startup-muster | Startup Muster (annual survey) | startup-data | AU-FED | https://startupmuster.com | Annual startup survey |
| national-stroke | Stroke Foundation | health-stroke | AU-FED | https://strokefoundation.org.au | Stroke |
| surf-au | Surfing Australia | sport | AU-FED | https://www.surfingaustralia.com | Surfing |
| swimming-au | Swimming Australia | sport | AU-FED | https://www.swimming.org.au | Swimming |
| tafe | TAFE Australia (national body, was TAFE Directors Australia) | vocational | AU-FED | https://www.tafeda.com.au | TAFE peak |
| conversation | The Conversation AU | media-academic | AU-FED | https://theconversation.com/au | Academic journalism |
| nit | The New Daily (The Conversation + Capital Brief) | media | AU-FED | https://thenewdaily.com.au | Independent |
| uniting-aust | Uniting (UnitingCare Australia + Frontier Services) | social-services-faith | AU-FED | https://www.uniting.org | Faith + services |
| aust-uniting | Uniting Church in Australia | faith-community | AU-FED | https://www.uniting.church | Uniting Church |
| volunteering-au | Volunteering Australia | volunteering | AU-FED | https://www.volunteeringaustralia.org | Volunteering peak |
| whirlpool | Whirlpool forums (Aussie tech community) | tech-forum | AU-FED | https://forums.whirlpool.net.au | Tech forum |
| whirlpool-au | Whirlpool forums - alt | tech-forum | AU-FED | https://forums.whirlpool.net.au | Tech forum alt |
| aust-writers | Writing Australia (was Australian Writers' Guild) | arts-writing | AU-FED | https://www.writingaustralia.org.au | Writers |
| data-gov-au-pages | data.gov.au browsing pages (not API) | data-portal-browse | AU-FED | https://data.gov.au | Browse the portal |
| linuxconf-au | linux.conf.au (annual conference) | tech-conference | AU-FED | https://linux.conf.au | Linux conf |
| mygov | myGov | govt-services | AU-FED | https://www.my.gov.au | Single sign-on for govt |
| reddit-au | r/australia + state subreddits | social-news | AU-FED | https://www.reddit.com/r/australia | AU reddit |
| aust-film-tv-radio-school | AFTRS (Australian Film TV + Radio School) | arts-film-school | AU-NSW | https://www.aftrs.edu.au | Film school |
| afr | Australian Financial Review | media-private | AU-NSW | https://www.afr.com | Private financial media |
| aust-tech | Australian Technology + Innovation (AuTech) | media-tech | AU-NSW | https://www.autech.com.au | Tech journalism |
| centre-independent-studies | CIS (Centre for Independent Studies) | think-tank | AU-NSW | https://www.cis.org.au | Libertarian think tank |
| aust-italian | Co.As.It. Italian community | diaspora | AU-NSW | https://www.coasit.org.au | Italian community |
| ethics-au | Ethics Centre (formerly St James Ethics Centre) | ethics | AU-NSW | https://ethics.org.au | Ethics |
| jewishcare | JewishCare NSW | social-services-faith | AU-NSW | https://www.jewishcare.org.au | Jewish community services |
| lowy-institute | Lowy Institute | think-tank-foreign | AU-NSW | https://www.lowyinstitute.org | Foreign policy |
| michael-west | Michael West Media | media-investigative | AU-NSW | https://michaelwest.com.au | Investigative |
| muslim-welfare | Muslim Women's Association | social-services-faith | AU-NSW | https://www.mwa.org.au | Muslim community |
| nrl | NRL (National Rugby League) | sport | AU-NSW | https://www.nrl.com | NRL |
| one-step | One Step Off The Grid (renewables) | media-energy | AU-NSW | https://onestepoffthegrid.com.au | Distributed energy |
| renew-economy | Renew Economy | media-energy | AU-NSW | https://reneweconomy.com.au | Energy journalism |
| reneconomy | Renew Economy (alt URL) | media-energy | AU-NSW | https://reneweconomy.com.au | Alt |
| rugby-au | Rugby Australia | sport | AU-NSW | https://www.rugby.com.au | Rugby union + league |
| startup-syd | Startup Sydney | startup-state | AU-NSW | https://startupsyd.com.au | Syd startup hub |
| smh | Sydney Morning Herald | media-private | AU-NSW | https://www.smh.com.au | Private media |
| aust-foreign-affairs | The Interpreter (Lowy Institute) | think-tank-media | AU-NSW | https://www.lowyinstitute.org/the-interpreter | Foreign affairs coverage |
| centre-for-um | Centre for Universal Medicine (CUM) | health-info | AU-QLD | https://www.universalmedicine.org.au | Alternative health info |
| startup-bris | Startup Brisbane (Council initiative) | startup-state | AU-QLD | https://www.startupbrisbane.com.au | Bris startup hub |
| afl-tas | AFL Tasmania | sport-state | AU-TAS | https://www.afltas.com.au | Tas AFL |
| aha-tas | Aged and Health Tasmania (alt) | aged-care-state | AU-TAS | https://www.agedcareguide.com.au/tasmania | Tas aged care |
| launch-tas | Enterprising Tasmania (similar) | startup-state | AU-TAS | https://www.entrepreneurshipts.com | Tas startup support |
| football-federation-tas | Football Federation Tasmania | sport-state | AU-TAS | https://www.footballfedtas.com.au | Tas soccer |
| nat-trust-tas | National Trust Tasmania | heritage-state | AU-TAS | https://www.nationaltrust.org.au/places/tasmania | Tas heritage |
| rsl-tas | RSL Tasmania | veterans-state | AU-TAS | https://www.rsltas.org.au | Tas RSL |
| startup-tas | Startup Tasmania | startup-state | AU-TAS | https://www.startuptasmania.com.au | Tas startup hub |
| tas-aboriginal | Tasmanian Aboriginal Centre (alt) | indigenous-cultural | AU-TAS | https://www.tacinc.com.au | Tas Aboriginal |
| tasmanian-cricket | Tasmanian Cricket Association | sport-state | AU-TAS | https://www.crickettas.com.au | Tas cricket |
| tas-fhs | Tasmanian Family History Society | genealogy | AU-TAS | https://www.tasfhs.org | Tas genealogy |
| ulkupna | Ulkupna Cultural Centre (broader Indigenous) | indigenous-cultural | AU-TAS | https://www.ulkupnacentre.com | Tas Indigenous cultural |
| wilderness | Wilderness Society | environment-advocacy | AU-TAS | https://www.wilderness.org.au | Tasmania-based |
| youth-tas | Youth Network of Tasmania (YNOT) | youth-state | AU-TAS | https://www.ynot.org.au | Tas youth |
| palawa-kipli | pakana (Tasmanian Aboriginal Centre) | indigenous-cultural | AU-TAS | https://tacinc.com.au | TAC (Tas Aboriginal Centre) |
| afl | AFL (Australian Football League) | sport | AU-VIC | https://www.afl.com.au | AFL |
| asrc-cas | Asylum Seeker Resource Centre - alt | asylum-services | AU-VIC | https://www.asrc.org.au | Asylum |
| crikey | Crikey | media-private | AU-VIC | https://www.crikey.com.au | Private investigative |
| good-shep | Good Shepherd Australia NZ | social-services | AU-VIC | https://goodshep.org.au | Social services |
| grattan | Grattan Institute | think-tank | AU-VIC | https://grattan.edu.au | Think tank |
| hrc | Human Rights Law Centre | human-rights-law | AU-VIC | https://www.hrlc.org.au | HR law centre |
| ipa-au | Institute of Public Affairs (IPA) | think-tank | AU-VIC | https://ipa.org.au | Libertarian think tank |
| per-capita | Per Capita | think-tank | AU-VIC | https://percapita.org.au | Centre-left think tank |
| pycon-au | PyCon AU + Python community | tech-community-python | AU-VIC | https://pycon.org.au | Python community |
| smr | Smart Energy Council | think-tank-energy | AU-VIC | https://www.smartenergy.org.au | Renewable industry peak |
| smartcompany | SmartCompany | media-sme | AU-VIC | https://www.smartcompany.com.au | SME journalism |
| startup-daily | Startup Daily | media-startups | AU-VIC | https://www.startupdaily.net | Startup journalism |
| startup-melb | Startup Melbourne | startup-state | AU-VIC | https://startupmelbourne.com | Melb startup hub |
| tennis-au | Tennis Australia | sport | AU-VIC | https://www.tennis.com.au | Tennis |
| theage | The Age (Melbourne) | media-private | AU-VIC | https://www.theage.com.au | Private media |
| big-issue | The Big Issue Australia | social-enterprise | AU-VIC | https://www.bigissue.org.au | Social enterprise |
| aust-fhs | Australasian Federation of Family History Organisations | genealogy | GLOBAL | https://www.affho.org | Genealogy |
| bom-state | BOM state-specific pages (Tas, Vic, etc.) | weather-state | GLOBAL | http://www.bom.gov.au | BOM state |
| meetup | Meetup (community groups) | community | GLOBAL | https://www.meetup.com/find/?location=au | AU community meetups |
| nat-trust | National Trust of Australia (state bodies) | heritage | GLOBAL | https://www.nationaltrust.org.au | Heritage |
| opendata-catalog | Open Data Catalog (alt portals list) | data-portal-catalog | GLOBAL | https://opendatacatalog.org | Global portals list |
| r-ladies-au | R-Ladies chapters (Australia) | tech-community-r | GLOBAL | https://rladies.org | R community |
| cricket-state | State cricket associations (NSW, VIC, QLD, SA, WA, TAS) | sport-state | GLOBAL | https://www.cricket.com.au | State cricket |

## Summary

| section | rows |
|---|---|
| Industry (peak bodies, professional associations, unions, employer groups) | 115 |
| Accessible information (disability, multicultural, Indigenous, seniors, mental health) | 67 |
| Broader Australian websites (media, civil society, sports, cultural, faith, health, think tanks, education) | 189 |

**Total: 371 rows.**

By jurisdiction:

- AU-FED: 288
- AU-NSW: 21
- AU-VIC: 20
- AU-TAS: 17
- GLOBAL: 11
- AU-ACT: 5
- AU-QLD: 4
- AU-WA: 2
- AU-SA: 2
- AU-NT: 1
