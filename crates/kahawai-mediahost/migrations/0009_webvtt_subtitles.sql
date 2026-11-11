UPDATE catalog_files SET reprobe_required=1
 WHERE error='' AND EXISTS (
   SELECT 1 FROM json_each(streams_json,'$.subtitles')
    WHERE json_extract(value,'$.format')='unknown');
