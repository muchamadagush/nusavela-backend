-- Migration 0012: Seed verified HTTPS non-redirecting ANTARA News regional RSS feeds per province
UPDATE provinces AS p
SET rss_news_urls = v.urls
FROM (VALUES
  ('11', ARRAY['https://aceh.antaranews.com/rss/terkini.xml']),
  ('12', ARRAY['https://sumut.antaranews.com/rss/terkini.xml']),
  ('13', ARRAY['https://sumbar.antaranews.com/rss/terkini.xml']),
  ('14', ARRAY['https://riau.antaranews.com/rss/terkini.xml']),
  ('15', ARRAY['https://jambi.antaranews.com/rss/terkini.xml']),
  ('16', ARRAY['https://sumsel.antaranews.com/rss/terkini.xml']),
  ('17', ARRAY['https://bengkulu.antaranews.com/rss/terkini.xml']),
  ('18', ARRAY['https://lampung.antaranews.com/rss/terkini.xml']),
  ('19', ARRAY['https://babel.antaranews.com/rss/terkini.xml']),
  ('21', ARRAY['https://kepri.antaranews.com/rss/terkini.xml']),
  ('31', ARRAY['https://megapolitan.antaranews.com/rss/terkini.xml']),
  ('32', ARRAY['https://jabar.antaranews.com/rss/terkini.xml']),
  ('33', ARRAY['https://jateng.antaranews.com/rss/terkini.xml']),
  ('34', ARRAY['https://jogja.antaranews.com/rss/terkini.xml']),
  ('35', ARRAY['https://jatim.antaranews.com/rss/terkini.xml']),
  ('36', ARRAY['https://banten.antaranews.com/rss/terkini.xml']),
  ('51', ARRAY['https://bali.antaranews.com/rss/terkini.xml']),
  ('52', ARRAY['https://mataram.antaranews.com/rss/terkini.xml']),
  ('53', ARRAY['https://kupang.antaranews.com/rss/terkini.xml']),
  ('61', ARRAY['https://kalbar.antaranews.com/rss/terkini.xml']),
  ('62', ARRAY['https://kalteng.antaranews.com/rss/terkini.xml']),
  ('63', ARRAY['https://kalsel.antaranews.com/rss/terkini.xml']),
  ('64', ARRAY['https://kaltim.antaranews.com/rss/terkini.xml']),
  ('65', ARRAY['https://kaltara.antaranews.com/rss/terkini.xml']),
  ('71', ARRAY['https://manado.antaranews.com/rss/terkini.xml']),
  ('72', ARRAY['https://sulteng.antaranews.com/rss/terkini.xml']),
  ('73', ARRAY['https://makassar.antaranews.com/rss/terkini.xml']),
  ('74', ARRAY['https://sultra.antaranews.com/rss/terkini.xml']),
  ('75', ARRAY['https://gorontalo.antaranews.com/rss/terkini.xml']),
  ('81', ARRAY['https://ambon.antaranews.com/rss/terkini.xml']),
  ('91', ARRAY['https://papua.antaranews.com/rss/terkini.xml']),
  ('94', ARRAY['https://papuatengah.antaranews.com/rss/terkini.xml'])
) AS v(id, urls)
WHERE p.id = v.id
  AND cardinality(p.rss_news_urls) = 0;
